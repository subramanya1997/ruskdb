//! The functions `moving_fn` knows without a script engine, and arithmetic
//! with what they return.

use ruskdb_common::Result;

use super::options::not_yet;

/// What to compute from the values in a window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Formula {
    Number(f64),
    Max,
    Min,
    Sum,
    Mean,
    /// The later a value, the more it counts.
    Linear,
    /// From the mean given.
    Deviation(Box<Formula>),
    Exponential(f64),
    /// Follows a trend.
    Trend(f64, f64),
    /// Follows a trend and a season.
    Season {
        alpha: f64,
        beta: f64,
        gamma: f64,
        period: usize,
        multiplied: bool,
    },
    Math(Box<Formula>, char, Box<Formula>),
}

const MAX_LENGTH: usize = 1000;
const MAX_DEPTH: usize = 20;

struct Reader<'a> {
    text: &'a str,
    rest: &'a str,
}

impl Formula {
    pub fn parse(text: &str) -> Result<Self> {
        let mut reader = Reader { text, rest: text };
        if text.len() > MAX_LENGTH {
            return Err(reader.unknown());
        }
        reader.takes("return ");
        let formula = reader.sum(0)?;
        reader.takes(";");
        match reader.rest.trim().is_empty() {
            true => Ok(formula),
            false => Err(reader.unknown()),
        }
    }

    pub fn compute(&self, values: &[f64]) -> Result<f64> {
        let sum = || values.iter().fold(0.0, |sum, value| sum + value);
        Ok(match self {
            Formula::Number(number) => *number,
            Formula::Max => values.iter().copied().reduce(f64::max).unwrap_or(f64::NAN),
            Formula::Min => values.iter().copied().reduce(f64::min).unwrap_or(f64::NAN),
            Formula::Sum => sum(),
            Formula::Mean => sum() / values.len() as f64,
            Formula::Linear if values.is_empty() => f64::NAN,
            Formula::Linear => {
                let weighted = values.iter().zip(1..).map(|(value, weight)| value * f64::from(weight));
                weighted.sum::<f64>() / (1..=values.len()).sum::<usize>() as f64
            }
            Formula::Deviation(mean) => {
                let mean = mean.compute(values)?;
                let squares = values.iter().map(|value| (value - mean).powi(2)).sum::<f64>();
                (squares / values.len() as f64).sqrt()
            }
            Formula::Exponential(alpha) => values
                .iter()
                .copied()
                .reduce(|mean, value| value * alpha + mean * (1.0 - alpha))
                .unwrap_or(f64::NAN),
            Formula::Trend(alpha, beta) => {
                let Some((first, rest)) = values.split_first() else { return Ok(f64::NAN) };
                let (mut level, mut slope) = (*first, 0.0);
                for value in rest {
                    let next = alpha * value + (1.0 - alpha) * (level + slope);
                    slope = beta * (next - level) + (1.0 - beta) * slope;
                    level = next;
                }
                level
            }
            Formula::Season { period, .. } if values.len() < 2 * period => {
                return Err(super::options::refused(format!(
                    "Holt-Winters aggregation requires at least (2 * period == 2 * {period} == {}) data-points to \
                     function.  Only [{}] were provided.",
                    2 * period,
                    values.len()
                )));
            }
            Formula::Season { alpha, beta, gamma, period, multiplied } => {
                season(values, [*alpha, *beta, *gamma], *period, *multiplied)
            }
            Formula::Math(a, sign, b) => {
                let (a, b) = (a.compute(values)?, b.compute(values)?);
                match sign {
                    '+' => a + b,
                    '-' => a - b,
                    '*' => a * b,
                    _ => a / b,
                }
            }
        })
    }
}

/// The next value after Holt and Winters. The first two periods say what
/// level and slope to start with.
fn season(values: &[f64], [alpha, beta, gamma]: [f64; 3], period: usize, multiplied: bool) -> f64 {
    // Keeps divisions by zero away.
    let padding = if multiplied { 1e-10 } else { 0.0 };
    let values: Vec<f64> = values.iter().map(|value| value + padding).collect();
    let count = period as f64;
    let (first, second) = (&values[..period], &values[period..2 * period]);
    let mut level = first.iter().sum::<f64>() / count;
    let mut slope = first.iter().zip(second).map(|(a, b)| (b - a) / count).sum::<f64>() / count;
    let mut before = 0.0;
    let mut seasons: Vec<f64> =
        first.iter().map(|value| if level == 0.0 { 0.0 } else { value / level }).collect();
    for (at, value) in values.iter().enumerate().skip(period) {
        let season = seasons[at - period];
        let without = if multiplied { value / season } else { value - season };
        let next = alpha * without + (1.0 - alpha) * (level + before);
        slope = beta * (next - level) + (1.0 - beta) * before;
        let own = if multiplied { value / (level + before) } else { value - (level - before) };
        seasons.push(gamma * own + (1.0 - gamma) * season);
        (level, before) = (next, slope);
    }
    let season = seasons[values.len() - period];
    if multiplied { (level + slope) * season } else { level + slope + season }
}

impl Reader<'_> {
    fn unknown(&self) -> ruskdb_common::Error {
        not_yet(format!("The script [{}] of [moving_fn]", self.text.chars().take(200).collect::<String>()))
    }

    fn takes(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start();
        match self.rest.strip_prefix(token) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn needs(&mut self, token: &str) -> Result<()> {
        if self.takes(token) { Ok(()) } else { Err(self.unknown()) }
    }

    fn sum(&mut self, depth: usize) -> Result<Formula> {
        let mut left = self.product(depth)?;
        loop {
            let sign = match () {
                () if self.takes("+") => '+',
                () if self.takes("-") => '-',
                () => return Ok(left),
            };
            left = Formula::Math(Box::new(left), sign, Box::new(self.product(depth)?));
        }
    }

    fn product(&mut self, depth: usize) -> Result<Formula> {
        let mut left = self.one(depth)?;
        loop {
            let sign = match () {
                () if self.takes("*") => '*',
                () if self.takes("/") => '/',
                () => return Ok(left),
            };
            left = Formula::Math(Box::new(left), sign, Box::new(self.one(depth)?));
        }
    }

    fn number(&mut self) -> Result<f64> {
        self.rest = self.rest.trim_start();
        let end = self.rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(self.rest.len());
        let number = self.rest[..end].parse().map_err(|_| self.unknown())?;
        self.rest = &self.rest[end..];
        Ok(number)
    }

    fn argument(&mut self) -> Result<f64> {
        self.needs(",")?;
        self.number()
    }

    fn one(&mut self, depth: usize) -> Result<Formula> {
        if depth > MAX_DEPTH {
            return Err(self.unknown());
        }
        if self.takes("(") {
            let inner = self.sum(depth + 1)?;
            self.needs(")")?;
            return Ok(inner);
        }
        if !self.takes("MovingFunctions.") {
            return self.number().map(Formula::Number);
        }
        let end = self.rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(self.rest.len());
        let (name, rest) = self.rest.split_at(end);
        self.rest = rest;
        self.needs("(")?;
        self.needs("values")?;
        let formula = match name {
            "max" => Formula::Max,
            "min" => Formula::Min,
            "sum" => Formula::Sum,
            "unweightedAvg" => Formula::Mean,
            "linearWeightedAvg" => Formula::Linear,
            "stdDev" => {
                self.needs(",")?;
                Formula::Deviation(Box::new(self.sum(depth + 1)?))
            }
            "ewma" => Formula::Exponential(self.argument()?),
            "holt" => Formula::Trend(self.argument()?, self.argument()?),
            "holtWinters" => {
                let (alpha, beta, gamma) = (self.argument()?, self.argument()?, self.argument()?);
                let period = self.argument()?;
                self.needs(",")?;
                let multiplied = self.takes("true");
                if !multiplied {
                    self.needs("false")?;
                }
                if period < 1.0 || period.fract() != 0.0 {
                    return Err(self.unknown());
                }
                Formula::Season { alpha, beta, gamma, period: period as usize, multiplied }
            }
            _ => return Err(self.unknown()),
        };
        self.needs(")")?;
        Ok(formula)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers of Elasticsearch 9.6.
    #[test]
    fn functions_compute_what_elasticsearch_does() {
        let values = [1.5, 6.0, 10.0, 14.0];
        for (script, expected) in [
            ("MovingFunctions.holt(values, 0.3, 0.1)", 8.004465),
            ("MovingFunctions.linearWeightedAvg(values)", 9.95),
            ("MovingFunctions.holtWinters(values, 0.3, 0.1, 0.2, 2, false)", 9.643435),
            ("MovingFunctions.holtWinters(values, 0.3, 0.1, 0.2, 2, true)", 9.16127999995927),
            ("return MovingFunctions.max(values) - MovingFunctions.min(values) * 2;", 11.0),
            ("MovingFunctions.sum(values)/(1+1)", 15.75),
        ] {
            let computed = Formula::parse(script).unwrap().compute(&values).unwrap();
            assert!((computed - expected).abs() < 1e-12, "{script}: {computed}");
        }
        let three = Formula::parse("MovingFunctions.stdDev(values, MovingFunctions.unweightedAvg(values))");
        assert_eq!(three.unwrap().compute(&values[..3]).unwrap(), 3.4721111093332766);
        let ewma = Formula::parse("MovingFunctions.ewma(values, 0.3)").unwrap();
        assert!((ewma.compute(&values[..3]).unwrap() - 4.995).abs() < 1e-12);
    }

    #[test]
    fn other_scripts_are_refused() {
        let deep = "(".repeat(500);
        for script in ["", "values[0]", "MovingFunctions.max(values", "if (true) { 1 }", &deep, "1 2"] {
            assert!(Formula::parse(script).is_err(), "{script}");
        }
    }
}
