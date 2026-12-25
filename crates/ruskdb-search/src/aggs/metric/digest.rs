//! A t-digest: the distribution of numbers, exact for a few and in ever
//! coarser steps towards the middle for many.

use serde::{Deserialize, Serialize};

/// Numbers kept as they are, for each unit of compression.
const EXACT: f64 = 20.0;

/// The most that are, however high the compression.
const MOST_EXACT: f64 = 1_000_000.0;

/// Numbers gathered before they are worked in.
const BUFFER: usize = 8192;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Digest {
    compression: f64,
    min: f64,
    max: f64,
    /// In ascending order.
    means: Vec<f64>,
    /// How many numbers each mean stands for. Empty if that is always one.
    weights: Vec<f64>,
    /// Not worked in yet.
    fresh: Vec<f64>,
}

impl Digest {
    pub fn new(compression: f64) -> Self {
        Self { compression, min: f64::INFINITY, max: f64::NEG_INFINITY, ..Self::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.means.is_empty() && self.fresh.is_empty()
    }

    pub fn add(&mut self, number: f64) {
        self.fresh.push(number);
        if self.fresh.len() >= BUFFER {
            self.settle();
        }
    }

    pub fn add_all(&mut self, numbers: impl Iterator<Item = f64>) {
        self.fresh.extend(numbers);
        if self.fresh.len() >= BUFFER {
            self.settle();
        }
    }

    /// Works in what was added. Everything below needs that.
    pub fn settle(&mut self) {
        if self.fresh.is_empty() {
            return;
        }
        let mut fresh = std::mem::take(&mut self.fresh);
        fresh.sort_unstable_by(f64::total_cmp);
        self.min = self.min.min(fresh[0]);
        self.max = self.max.max(fresh[fresh.len() - 1]);
        let weights = Vec::new();
        self.join(&Digest { means: fresh, weights, ..Self::default() });
    }

    pub fn merge(&mut self, mut other: Digest) {
        other.settle();
        self.settle();
        if other.means.is_empty() {
            return;
        }
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.join(&other);
    }

    fn weight(&self, at: usize) -> f64 {
        self.weights.get(at).copied().unwrap_or(1.0)
    }

    pub fn count(&self) -> f64 {
        if self.weights.is_empty() { self.means.len() as f64 } else { self.weights.iter().sum() }
    }

    /// Merges the sorted means of both.
    fn join(&mut self, other: &Digest) {
        let exact = self.weights.is_empty() && other.weights.is_empty();
        let total = self.means.len() + other.means.len();
        let (mut means, mut weights) = (Vec::with_capacity(total), Vec::new());
        let (mut a, mut b) = (0, 0);
        while a < self.means.len() || b < other.means.len() {
            let first = b == other.means.len() || (a < self.means.len() && self.means[a] <= other.means[b]);
            let (from, at) = if first { (&*self, &mut a) } else { (other, &mut b) };
            let (mean, weight) = (from.means[*at], if exact { 1.0 } else { from.weight(*at) });
            *at += 1;
            if exact {
                means.push(mean);
                continue;
            }
            // Many numbers may be the same.
            match weights.last_mut() {
                Some(held) if means.last() == Some(&mean) => *held += weight,
                _ => {
                    means.push(mean);
                    weights.push(weight);
                }
            }
        }
        (self.means, self.weights) = (means, weights);
        let compression = self.compression.max(20.0);
        let most = if exact { (compression * EXACT).min(MOST_EXACT) } else { compression * 8.0 };
        if self.means.len() as f64 > most {
            self.compress(compression.min(MOST_EXACT / 10.0));
        }
    }

    /// Joins neighbours as far as their share of the distribution allows:
    /// the less, the closer to an end.
    fn compress(&mut self, compression: f64) {
        let count = self.count();
        let limit = |before: f64| {
            let q = before / count;
            4.0 * count * q * (1.0 - q) / compression
        };
        let (mut means, mut weights): (Vec<f64>, Vec<f64>) = Default::default();
        let mut before = 0.0;
        for at in 0..self.means.len() {
            let (mean, weight) = (self.means[at], self.weight(at));
            if let (Some(last), Some(held)) = (means.last_mut(), weights.last_mut()) {
                let joined = *held + weight;
                // The ends stay by themselves.
                let inner = at + 1 < self.means.len() && means_differ(before);
                if inner && joined <= limit(before).min(limit(before + joined)) {
                    *held = joined;
                    *last += (mean - *last) * weight / joined;
                    continue;
                }
                before += *held;
            }
            means.push(mean);
            weights.push(weight);
        }
        (self.means, self.weights) = (means, weights);
    }

    /// The number that a share `q` of all is not above.
    pub fn quantile(&self, q: f64) -> f64 {
        let last = self.means.len().wrapping_sub(1);
        if self.means.is_empty() {
            return f64::NAN;
        }
        if self.weights.is_empty() {
            let index = q * last as f64;
            let low = index.floor() as usize;
            let (from, to) = (self.means[low.min(last)], self.means[(low + 1).min(last)]);
            return from + (index - low as f64) * (to - from);
        }
        let count = self.count();
        let index = q * count;
        let (first, end) = (self.weights[0], self.weights[last]);
        if index < 1.0 {
            return self.min;
        }
        if first > 1.0 && index < first / 2.0 {
            return self.min + (index - 1.0) / (first / 2.0 - 1.0) * (self.means[0] - self.min);
        }
        if index > count - 1.0 {
            return self.max;
        }
        if end > 1.0 && count - index <= end / 2.0 {
            return self.max - (count - index - 1.0) / (end / 2.0 - 1.0) * (self.max - self.means[last]);
        }
        let mut before = first / 2.0;
        for at in 0..last {
            let step = (self.weights[at] + self.weights[at + 1]) / 2.0;
            if before + step > index {
                let share = (index - before) / step;
                return self.means[at] + share * (self.means[at + 1] - self.means[at]);
            }
            before += step;
        }
        self.max
    }

    /// The share of all that is not above `x`, with half of what equals it
    /// at the ends.
    pub fn share(&self, x: f64) -> f64 {
        let last = self.means.len().wrapping_sub(1);
        if self.means.is_empty() {
            return f64::NAN;
        }
        if x < self.min {
            return 0.0;
        }
        if x > self.max {
            return 1.0;
        }
        if last == 0 || self.min == self.max {
            return 0.5;
        }
        let count = self.count();
        let equal = |at: &usize| self.means[*at] == x;
        if x == self.min {
            let same: f64 = (0..=last).take_while(equal).map(|at| self.weight(at)).sum();
            return same / 2.0 / count;
        }
        if x == self.max {
            let same: f64 = (0..=last).rev().take_while(equal).map(|at| self.weight(at)).sum();
            return 1.0 - same / 2.0 / count;
        }
        let between = |x: f64, from: f64, to: f64| if to > from { (x - from) / (to - from) } else { 0.5 };
        let (mut before, mut left) = (0.0, (self.means[1] - self.means[0]) / 2.0);
        for at in 0..last {
            let right = (self.means[at + 1] - self.means[at]) / 2.0;
            let mean = self.means[at];
            if x < mean + right {
                let share = between(x, mean - left, mean + right).max(0.0);
                return (before + self.weight(at) * share) / count;
            }
            before += self.weight(at);
            left = right;
        }
        let mean = self.means[last];
        match x < mean + left {
            true => (before + self.weight(last) * between(x, mean - left, mean + left)) / count,
            false => 1.0,
        }
    }

    /// The median of how far the numbers are from their median.
    pub fn deviation(&self) -> f64 {
        let median = self.quantile(0.5);
        let mut away: Vec<(f64, f64)> =
            (0..self.means.len()).map(|at| ((self.means[at] - median).abs(), self.weight(at))).collect();
        away.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let (means, weights): (Vec<f64>, Vec<f64>) = away.into_iter().unzip();
        let (min, max) = (means.first().copied(), means.last().copied());
        let weights = if self.weights.is_empty() { Vec::new() } else { weights };
        let away = Digest {
            compression: self.compression,
            min: min.unwrap_or(f64::NAN),
            max: max.unwrap_or(f64::NAN),
            means,
            weights,
            fresh: Vec::new(),
        };
        away.quantile(0.5)
    }

    /// The least and greatest numbers that are not outliers.
    pub fn whiskers(&self) -> (f64, f64) {
        let (low, high) = (self.quantile(0.25), self.quantile(0.75));
        let reach = 1.5 * (high - low);
        let lower = self.means.iter().find(|mean| **mean > low - reach);
        let upper = self.means.iter().rev().find(|mean| **mean <= high + reach);
        (lower.copied().unwrap_or(f64::NAN), upper.copied().unwrap_or(f64::NEG_INFINITY))
    }

    pub fn ends(&self) -> (f64, f64) {
        (self.min, self.max)
    }
}

/// Whether anything stands before the one being filled.
fn means_differ(before: f64) -> bool {
    before > 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(numbers: impl Iterator<Item = f64>) -> Digest {
        let mut digest = Digest::new(100.0);
        digest.add_all(numbers);
        digest.settle();
        digest
    }

    #[test]
    fn few_numbers_are_exact() {
        let digest = of([1.0, 1.0, 1.0, 4.0, 10.0, 20.0, 20.0, 30.0, 100.0].into_iter());
        for (q, number) in [(0.1, 1.0), (0.33, 2.92), (0.5, 10.0), (0.9, 44.0), (1.0, 100.0)] {
            assert!((digest.quantile(q) - number).abs() < 1e-12, "{q}");
        }
        let ninths = [(0.0, 0.0), (1.0, 1.5), (2.0, 8.0 / 3.0), (4.0, 10.0 / 3.0), (20.0, 6.0), (100.0, 8.5)];
        for (x, share) in ninths {
            assert!((digest.share(x) - share / 9.0).abs() < 1e-12, "{x}");
        }
        assert_eq!(digest.deviation(), 9.0);
        assert_eq!(digest.whiskers(), (1.0, 30.0));
    }

    /// However the numbers come together, shares are off by little, and by
    /// less at the ends.
    #[test]
    fn many_numbers_are_close() {
        let numbers: Vec<f64> = (0..200_000u64).map(|i| (i * 7919 % 200_003) as f64).collect();
        let mut parts: Vec<Digest> = numbers.chunks(30_001).map(|part| of(part.iter().copied())).collect();
        let mut all = parts.pop().unwrap();
        parts.into_iter().for_each(|part| all.merge(part));
        assert!(all.means.len() < 1000, "{}", all.means.len());
        assert_eq!(all.count(), 200_000.0);
        for q in [0.001, 0.01, 0.25, 0.5, 0.9, 0.999] {
            let off = (all.quantile(q) / 200_003.0 - q).abs();
            assert!(off < 0.02 * (q * (1.0 - q)).sqrt(), "{q} is off by {off}");
            assert!((all.share(all.quantile(q)) - q).abs() < 0.005);
        }
    }
}
