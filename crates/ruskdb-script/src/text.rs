//! Building strings within bounds, and numbers as Java writes them.

use crate::error::Result;
use crate::meter;

/// A string being put together. It may not grow past what memory is left.
pub(crate) struct Out {
    text: String,
    /// How long the text may get before the budget is looked at again.
    room: usize,
}

impl Out {
    pub fn new() -> Self {
        Self { text: String::new(), room: 0 }
    }

    pub fn push(&mut self, more: &str) -> Result<()> {
        if self.text.len() + more.len() > self.room {
            let next = (self.text.len() + more.len()).max(256) * 2;
            meter::reserve(next)?;
            self.room = next;
        }
        self.text.push_str(more);
        Ok(())
    }

    pub fn push_char(&mut self, c: char) -> Result<()> {
        self.push(c.encode_utf8(&mut [0; 4]))
    }

    /// Writes something that contains further values.
    pub fn nested(&mut self, write: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let _depth = meter::descend(1)?;
        meter::work(1);
        meter::check(None)?;
        write(self)
    }

    pub fn so_far(&self) -> &str {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn finish(self) -> String {
        meter::work(self.text.len() / 64);
        self.text
    }
}

/// `Double.toString`.
pub(crate) fn java_double(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let mut digits = format!("{v:e}");
    if !digits.contains('.') {
        // Where one digit is enough Java takes two if that is closer, as in
        // 4.9E-324.
        let closer = format!("{v:.1e}");
        if closer.parse() == Ok(v) {
            digits = closer.replace(".0", "");
        }
    }
    arrange(&digits, v.abs(), v == 0.0)
}

/// `Float.toString`.
pub(crate) fn java_float(v: f32) -> String {
    if !v.is_finite() {
        return java_double(v as f64);
    }
    let mut digits = format!("{v:e}");
    if !digits.contains('.') {
        let closer = format!("{v:.1e}");
        if closer.parse() == Ok(v) {
            digits = closer.replace(".0", "");
        }
    }
    arrange(&digits, v.abs() as f64, v == 0.0)
}

/// Turns the shortest digits, as Rust gives them in `1.25e-3`, into Java's
/// layout: plain between 0.001 and 10,000,000, with an exponent outside.
fn arrange(shortest: &str, size: f64, zero: bool) -> String {
    let (number, exponent) = shortest.split_once('e').unwrap_or((shortest, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, number) = number.strip_prefix('-').map_or(("", number), |n| ("-", n));
    if zero {
        return format!("{sign}0.0");
    }
    let digits: String = number.chars().filter(|c| *c != '.').collect();
    if !(1e-3..1e7).contains(&size) {
        let (first, rest) = digits.split_at(1);
        return format!("{sign}{first}.{}E{exponent}", if rest.is_empty() { "0" } else { rest });
    }
    if exponent < 0 {
        return format!("{sign}0.{}{digits}", "0".repeat((-exponent - 1) as usize));
    }
    let whole = exponent as usize + 1;
    if digits.len() <= whole {
        return format!("{sign}{digits}{}.0", "0".repeat(whole - digits.len()));
    }
    let (whole, fraction) = digits.split_at(whole);
    format!("{sign}{whole}.{fraction}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_read_as_in_java() {
        let cases = [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (100.5, "100.5"),
            (0.001, "0.001"),
            (0.0001, "1.0E-4"),
            (1e7, "1.0E7"),
            (9_999_999.0, "9999999.0"),
            (123_456_789.125, "1.23456789125E8"),
            (1e300, "1.0E300"),
            (f64::MAX, "1.7976931348623157E308"),
            (f64::NEG_INFINITY, "-Infinity"),
        ];
        for (value, text) in cases {
            assert_eq!(java_double(value), text);
        }
    }

    #[test]
    fn floats_have_the_digits_a_float_has() {
        assert_eq!(java_float(1.1), "1.1");
        assert_eq!(java_float(3.4e38), "3.4E38");
    }
}
