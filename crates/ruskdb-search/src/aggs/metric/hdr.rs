//! A histogram of positive numbers in steps that grow with them, which
//! keeps a number of significant digits.

use serde::{Deserialize, Serialize};

use crate::aggs::value::NumberMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Histogram {
    /// Steps between a power of two and the next are two to this.
    bits: u32,
    zeros: u64,
    /// Numbers in each step that has any, in ascending order.
    steps: Vec<(u32, u64)>,
}

/// Steps from one power of two to the next, as an exponent, for this many
/// significant digits.
pub(crate) fn bits_of(digits: u32) -> u32 {
    let steps = 2 * 10u64.pow(digits);
    steps.next_power_of_two().trailing_zeros() - 1
}

/// The step a number falls into.
#[inline]
pub(crate) fn step_of(number: f64, bits: u32) -> u32 {
    // The exponent and as much of the mantissa as counts.
    (number.to_bits() >> (52 - bits)) as u32
}

impl Histogram {
    pub fn new(digits: u32) -> Self {
        Self { bits: bits_of(digits), ..Self::default() }
    }

    pub fn of(bits: u32, zeros: u64, mut steps: Vec<(u32, u64)>) -> Self {
        steps.sort_unstable();
        Self { bits, zeros, steps }
    }

    pub fn is_empty(&self) -> bool {
        self.zeros == 0 && self.steps.is_empty()
    }

    pub fn merge(&mut self, other: Histogram) {
        self.zeros += other.zeros;
        let mut counts: NumberMap<u32, u64> = self.steps.drain(..).collect();
        for (step, count) in other.steps {
            *counts.entry(step).or_default() += count;
        }
        self.steps = counts.into_iter().collect();
        self.steps.sort_unstable();
    }

    fn count(&self) -> u64 {
        self.zeros + self.steps.iter().map(|(_, count)| count).sum::<u64>()
    }

    /// The least number of a step.
    fn start(&self, step: u32) -> f64 {
        f64::from_bits(u64::from(step) << (52 - self.bits))
    }

    /// The number that `percent` of all are not above.
    pub fn percentile(&self, percent: f64) -> f64 {
        let total = self.count();
        if total == 0 {
            return f64::NAN;
        }
        let wanted = ((percent / 100.0 * total as f64 + 0.5) as u64).clamp(1, total);
        let mut seen = self.zeros;
        if seen >= wanted {
            return 0.0;
        }
        for (step, count) in &self.steps {
            seen += count;
            if seen >= wanted {
                let start = self.start(*step);
                if percent == 0.0 {
                    return start;
                }
                // The greatest number that is told apart from the next step:
                // one unit less, which is a step at the least number.
                let unit =
                    self.steps.first().map_or(0.0, |(first, _)| self.start(first + 1) - self.start(*first));
                return self.start(step + 1) - unit;
            }
        }
        f64::NAN
    }

    /// The percentage of numbers that are not above the step of this one.
    pub fn rank(&self, number: f64) -> f64 {
        if number < 0.0 {
            return 0.0;
        }
        let last = step_of(number, self.bits);
        let below = self.steps.iter().take_while(|(step, _)| *step <= last).map(|(_, count)| count);
        100.0 * (self.zeros + below.sum::<u64>()) as f64 / self.count() as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(digits: u32, numbers: &[f64]) -> Histogram {
        let one = |number: &f64| match *number {
            0.0 => Histogram::of(bits_of(digits), 1, Vec::new()),
            number => Histogram::of(bits_of(digits), 0, vec![(step_of(number, bits_of(digits)), 1)]),
        };
        let mut all = Histogram::new(digits);
        numbers.iter().map(one).for_each(|part| all.merge(part));
        all
    }

    #[test]
    fn steps_keep_the_digits_asked_for() {
        assert_eq!(of(3, &[1.0, 51.0, 151.0]).percentile(50.0), 51.0302734375);
        assert_eq!(of(2, &[3.0, 1e6]).percentile(100.0), 1003519.984375);
        assert_eq!(of(2, &[0.3]).percentile(50.0), 0.298828125);
        assert_eq!(of(2, &[0.0, 5.0]).percentile(50.0), 0.0);
        let several = of(2, &[1.0, 1.0, 1.0, 4.0, 10.0, 20.0, 20.0, 30.0, 100.0]);
        assert_eq!((several.percentile(0.0), several.percentile(90.0)), (1.0, 30.1171875));
        assert_eq!(several.rank(20.0), 700.0 / 9.0);
        assert_eq!(several.rank(0.5), 0.0);
    }
}
