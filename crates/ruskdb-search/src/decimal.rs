//! Numbers written along a pattern like `#,##0.00`, as Java's
//! `DecimalFormat` has them.

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DecimalFormat {
    prefix: String,
    suffix: String,
    /// Digits before the point that are always there.
    whole: usize,
    /// Digits after the point: at least and at most.
    fraction: (usize, usize),
    /// Digits between separators, if there are any.
    group: Option<usize>,
    /// Shown as so many parts of a whole.
    factor: f64,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Malformed(String);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Malformed pattern \"{}\"", self.0)
    }
}

/// Digits a pattern may ask for on either side of the point.
const MAX_DIGITS: usize = 340;

impl DecimalFormat {
    pub(crate) fn new(pattern: &str) -> Result<Self, Malformed> {
        let malformed = || Malformed(pattern.to_string());
        let mut format = Self {
            prefix: String::new(),
            suffix: String::new(),
            whole: 0,
            fraction: (0, 0),
            group: None,
            factor: 1.0,
        };
        let mut digits = String::new();
        let mut quoted = false;
        let mut chars = pattern.chars().peekable();
        while let Some(c) = chars.next() {
            let ended = !format.suffix.is_empty();
            let text = if digits.is_empty() { &mut format.prefix } else { &mut format.suffix };
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    text.push('\'');
                }
                '\'' => quoted = !quoted,
                _ if quoted => text.push(c),
                '#' | '0' | ',' | '.' if !ended => digits.push(c),
                // Exponents, and a pattern of its own for negative numbers.
                '#' | '0' | ',' | '.' | 'E' | ';' => return Err(malformed()),
                '%' | '\u{2030}' => {
                    format.factor = if c == '%' { 100.0 } else { 1000.0 };
                    text.push(c);
                }
                '\u{a4}' => text.push('$'),
                _ => text.push(c),
            }
        }
        if quoted || digits.len() > MAX_DIGITS {
            return Err(malformed());
        }
        let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
        // Digits that are always there are next to the point.
        let plain: String = whole.chars().filter(|c| *c != ',').collect();
        if plain.contains("0#") || fraction.contains("#0") || fraction.contains([',', '.']) {
            return Err(malformed());
        }
        format.group = whole.rfind(',').map(|at| whole.len() - at - 1);
        if format.group == Some(0) {
            return Err(malformed());
        }
        let zeros = |digits: &str| digits.chars().filter(|c| *c == '0').count();
        format.whole = zeros(&plain);
        format.fraction = (zeros(fraction), fraction.len());
        Ok(format)
    }

    pub(crate) fn write(&self, number: f64) -> String {
        if number.is_nan() {
            return "NaN".into();
        }
        let number = number * self.factor;
        let mut digits = match number.is_infinite() {
            true => "\u{221e}".to_string(),
            false => half_even(number.abs(), self.fraction.1),
        };
        let given = digits.split_once('.').map_or(0, |(_, fraction)| fraction.len());
        if given < self.fraction.0 && !number.is_infinite() {
            if given == 0 {
                digits.push('.');
            }
            digits.push_str(&"0".repeat(self.fraction.0 - given));
        }
        if let Some((_, fraction)) = digits.split_once('.') {
            let spare = fraction.len() - self.fraction.0.min(fraction.len());
            let zeros = fraction.bytes().rev().take(spare).take_while(|b| *b == b'0').count();
            digits.truncate(digits.len() - zeros);
        }
        let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
        let mut whole = whole.trim_start_matches('0').to_string();
        if whole.len() < self.whole {
            whole = format!("{}{whole}", "0".repeat(self.whole - whole.len()));
        }
        if whole.is_empty() && fraction.is_empty() {
            whole.push('0');
        }
        if let Some(group) = self.group {
            let mut at = whole.len();
            while at > group {
                at -= group;
                whole.insert(at, ',');
            }
        }
        let is_zero = whole.bytes().chain(fraction.bytes()).all(|b| matches!(b, b'0' | b','));
        let sign = if number < 0.0 || (is_zero && number.is_sign_negative()) { "-" } else { "" };
        let point = if fraction.is_empty() { "" } else { "." };
        format!("{}{sign}{whole}{point}{fraction}{}", self.prefix, self.suffix)
    }
}

/// `number` with so many digits after the point. The number is taken for
/// what it prints as, and a tie goes to the even digit.
fn half_even(number: f64, digits: usize) -> String {
    let text = format!("{number}");
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    if fraction.len() <= digits {
        return text;
    }
    let mut kept: Vec<u8> = whole.bytes().chain(fraction.bytes().take(digits)).collect();
    let rest = &fraction[digits..];
    let is_odd = kept.last().is_some_and(|last| (last - b'0') % 2 == 1);
    let tie = rest.starts_with('5') && rest[1..].bytes().all(|b| b == b'0');
    if (tie && is_odd) || (!tie && rest.as_bytes()[0] >= b'5') {
        let mut at = kept.len();
        loop {
            if at == 0 {
                kept.insert(0, b'1');
                break;
            }
            at -= 1;
            if kept[at] == b'9' {
                kept[at] = b'0';
            } else {
                kept[at] += 1;
                break;
            }
        }
    }
    let mut out = String::from_utf8(kept).unwrap_or_default();
    if digits > 0 {
        out.insert(out.len() - digits, '.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for (pattern, number, wanted) in [
            ("#.00", 1.0, "1.00"),
            ("#.00", 0.5, ".50"),
            ("#.0", 1.25, "1.2"),
            ("#.0", 1.35, "1.4"),
            ("0.###", 2.0, "2"),
            ("0.###", 1.23456, "1.235"),
            ("000", 7.0, "007"),
            ("#", 0.0, "0"),
            ("#,##0.00", 1234567.891, "1,234,567.89"),
            ("#", 999.5, "1000"),
            ("0.0", 9.96, "10.0"),
            ("0.00%", 0.1234, "12.34%"),
            ("$#,##0", -1500.0, "$-1,500"),
            ("'n: '0", 3.0, "n: 3"),
        ] {
            assert_eq!(DecimalFormat::new(pattern).unwrap().write(number), wanted, "{pattern} of {number}");
        }
        for pattern in ["0#", "0.#0", "0.0.0", "0E0", "0;(0)", "'0", "#,"] {
            assert!(DecimalFormat::new(pattern).is_err(), "{pattern}");
        }
    }
}
