//! How many different values there are: exactly for a few, and an estimate
//! in bounded memory for many (a HyperLogLog).

use serde::{Deserialize, Serialize};

/// Works on hashes, of which equal values have the same.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Sketch {
    /// A number that is known, and joined with nothing.
    Known(u64),
    /// Every hash, in ascending order.
    All(Vec<u64>),
    /// For each group of hashes, the longest run of zeros any starts with.
    Runs(Vec<u8>),
}

/// The groups there are, as an exponent, to be exact up to about this many
/// values.
pub(crate) fn precision_of(threshold: usize) -> u32 {
    let entries = (threshold as f64 / 0.75).ceil() as u64;
    (64 - (entries * 4).leading_zeros()).clamp(4, 18)
}

/// Values that are counted exactly.
fn exact(precision: u32) -> usize {
    (1usize << precision) * 3 / 16
}

fn note(runs: &mut [u8], precision: u32, hash: u64) {
    let group = (hash >> (64 - precision)) as usize;
    let run = ((hash << precision) | (1 << (precision - 1))).leading_zeros() as u8 + 1;
    runs[group] = runs[group].max(run);
}

/// A sketch being filled.
#[derive(Debug, Clone, Default)]
pub(crate) struct Distinct {
    /// A hash table of hashes, in which zero is a free place.
    table: Vec<u64>,
    count: usize,
    has_zero: bool,
    runs: Vec<u8>,
}

impl Distinct {
    #[inline]
    pub fn add(&mut self, hash: u64, precision: u32) {
        if !self.runs.is_empty() {
            return note(&mut self.runs, precision, hash);
        }
        if hash == 0 {
            self.has_zero = true;
            return;
        }
        if self.count * 4 >= self.table.len() * 3 {
            self.make_room(precision);
            if !self.runs.is_empty() {
                return note(&mut self.runs, precision, hash);
            }
        }
        if insert(&mut self.table, hash) {
            self.count += 1;
        }
    }

    fn make_room(&mut self, precision: u32) {
        let old = std::mem::take(&mut self.table);
        if self.count > exact(precision) {
            self.runs = vec![0; 1 << precision];
            old.into_iter().filter(|hash| *hash != 0).for_each(|hash| note(&mut self.runs, precision, hash));
            if self.has_zero {
                note(&mut self.runs, precision, 0);
            }
            return;
        }
        self.table = vec![0; (old.len() * 2).max(8)];
        for hash in old.into_iter().filter(|hash| *hash != 0) {
            insert(&mut self.table, hash);
        }
    }

    pub fn bytes(&self) -> usize {
        size_of::<Self>() + 8 * self.table.capacity() + self.runs.capacity()
    }

    pub fn finish(&self) -> Sketch {
        if !self.runs.is_empty() {
            return Sketch::Runs(self.runs.clone());
        }
        let mut all: Vec<u64> = self.table.iter().copied().filter(|hash| *hash != 0).collect();
        if self.has_zero {
            all.push(0);
        }
        all.sort_unstable();
        Sketch::All(all)
    }
}

/// False if it is there already.
#[inline]
fn insert(table: &mut [u64], hash: u64) -> bool {
    let mask = table.len() - 1;
    let mut at = hash as usize & mask;
    loop {
        match table[at] {
            0 => {
                table[at] = hash;
                return true;
            }
            held if held == hash => return false,
            _ => at = (at + 1) & mask,
        }
    }
}

impl Sketch {
    pub fn merge(self, other: Sketch, precision: u32) -> Sketch {
        match (self, other) {
            (Sketch::Known(a), other) => Sketch::Known(a + other.count()),
            (other, Sketch::Known(b)) => Sketch::Known(b + other.count()),
            (Sketch::All(mut a), Sketch::All(b)) => {
                a.extend(b);
                a.sort_unstable();
                a.dedup();
                match a.len() > exact(precision) {
                    true => Sketch::Runs(runs_of(&a, precision)),
                    false => Sketch::All(a),
                }
            }
            (Sketch::Runs(mut a), Sketch::All(b)) | (Sketch::All(b), Sketch::Runs(mut a)) => {
                b.into_iter().for_each(|hash| note(&mut a, precision, hash));
                Sketch::Runs(a)
            }
            (Sketch::Runs(mut a), Sketch::Runs(b)) => {
                a.iter_mut().zip(b).for_each(|(a, b)| *a = (*a).max(b));
                Sketch::Runs(a)
            }
        }
    }

    pub fn count(&self) -> u64 {
        match self {
            Sketch::Known(count) => *count,
            Sketch::All(all) => all.len() as u64,
            Sketch::Runs(runs) => estimate(runs),
        }
    }
}

fn runs_of(hashes: &[u64], precision: u32) -> Vec<u8> {
    let mut runs = vec![0; 1 << precision];
    hashes.iter().for_each(|&hash| note(&mut runs, precision, hash));
    runs
}

/// The estimator of Otmar Ertl ("New cardinality estimation algorithms for
/// HyperLogLog sketches"), which needs no tables of corrections.
fn estimate(runs: &[u8]) -> u64 {
    let groups = runs.len() as f64;
    let longest = 64 - runs.len().trailing_zeros() as usize;
    let mut with = vec![0u32; longest + 2];
    runs.iter().for_each(|&run| with[usize::from(run).min(longest + 1)] += 1);
    let share = |run: usize| f64::from(with[run]) / groups;

    let tau = |mut x: f64| {
        if x == 0.0 || x == 1.0 {
            return 0.0;
        }
        let (mut y, mut z) = (1.0, 1.0 - x);
        loop {
            x = x.sqrt();
            y *= 0.5;
            let next = z - (1.0 - x) * (1.0 - x) * y;
            if next == z {
                return z / 3.0;
            }
            z = next;
        }
    };
    let sigma = |mut x: f64| {
        if x == 1.0 {
            return f64::INFINITY;
        }
        let (mut y, mut z) = (1.0, x);
        loop {
            x *= x;
            let next = z + x * y;
            y += y;
            if next == z {
                return z;
            }
            z = next;
        }
    };
    let mut z = groups * tau(1.0 - share(longest + 1));
    for run in (1..=longest).rev() {
        z = 0.5 * (z + f64::from(with[run]));
    }
    z += groups * sigma(share(0));
    (groups * groups / (2.0 * std::f64::consts::LN_2 * z)).round() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggs::value::mix;

    #[test]
    fn counts_stay_close_however_they_are_joined() {
        for (threshold, most_off) in [(3000, 0.025), (100, 0.12)] {
            let precision = precision_of(threshold);
            for count in [0u64, 1, 90, 2500, 20_000, 300_000] {
                let mut parts = vec![Distinct::default(); 3];
                for i in 0..count {
                    parts[(i % 3) as usize].add(mix(i + 1), precision);
                    parts[(i % 2) as usize].add(mix(i + 1), precision);
                }
                let all = parts.iter().map(Distinct::finish).reduce(|a, b| a.merge(b, precision)).unwrap();
                let off = (all.count() as f64 - count as f64).abs();
                match count as usize <= threshold {
                    true => assert_eq!(off, 0.0, "{count}"),
                    false => assert!(off / count as f64 <= most_off, "{count} is off by {off}"),
                }
            }
        }
    }

    #[test]
    fn precision_follows_the_threshold() {
        assert_eq!([0, 1, 100, 3000, 40_000].map(precision_of), [4, 4, 10, 14, 18]);
    }
}
