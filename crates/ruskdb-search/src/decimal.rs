//! Number formats such as `#,##0.00`, in the notation of Java's
//! `DecimalFormat`.

use std::fmt::{Display, LowerExp};

/// A number format.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decimal {
    /// What stands before and after the digits.
    positive: (String, String),
    negative: (String, String),
    /// Least number of digits before the point.
    whole: usize,
    /// Digits between two separators, or none.
    group: usize,
    /// Least and greatest number of digits after the point.
    fraction: (usize, usize),
    /// Whether the point is there even with nothing after it.
    shows_point: bool,
    /// 100 for percent, 1000 for per mille.
    scale: u32,
    exponent: Option<Exponent>,
}

/// How numbers with an exponent are written.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Exponent {
    /// Least number of its digits.
    least: usize,
    /// Greatest number of digits before the point. If it is more than there
    /// have to be, exponents are multiples of it.
    whole: usize,
}

/// More digits than any number has. Counts in a pattern are cut to this.
const MAX_DIGITS: usize = 340;

/// What a pattern, or the part of it for negative numbers, is made of.
#[derive(Default)]
struct Affixed {
    before: String,
    digits: String,
    /// Least number of digits of an exponent.
    exponent: Option<usize>,
    after: String,
    scale: Option<u32>,
}

impl Affixed {
    /// Reads up to a `;`, and returns what follows it.
    fn parse<'p>(part: &'p str, pattern: &str) -> Result<(Self, Option<&'p str>), String> {
        let mut out = Self::default();
        let (mut quoted, mut ended) = (false, false);
        let mut chars = part.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let next = chars.peek().map(|(_, next)| *next);
            match c {
                // They belong together even with a text in between.
                '#' | '0' | ',' | '.' if !quoted => {
                    if c == '.' && out.digits.contains('.') {
                        return Err(format!("Multiple decimal separators in pattern \"{pattern}\""));
                    }
                    out.digits.push(c);
                    ended = false;
                    continue;
                }
                'E' if !quoted && !ended && !out.digits.is_empty() => {
                    let mut zeros = 0;
                    while chars.next_if(|(_, c)| *c == '0').is_some() {
                        zeros += 1;
                    }
                    if zeros == 0 {
                        return Err(format!("Malformed exponential pattern \"{pattern}\""));
                    }
                    (out.exponent, ended) = (Some(zeros), true);
                    continue;
                }
                _ => {}
            }
            ended = !out.digits.is_empty();
            let text = if ended { &mut out.after } else { &mut out.before };
            match c {
                '\'' if next == Some('\'') => {
                    chars.next();
                    text.push('\'');
                }
                '\'' => quoted = !quoted,
                c if quoted => text.push(c),
                ';' => return Ok((out, Some(&part[at + 1..]))),
                '%' | '\u{2030}' => {
                    if out.scale.replace(if c == '%' { 100 } else { 1000 }).is_some() {
                        return Err(format!(
                            "Too many percent/per mille characters in pattern \"{pattern}\""
                        ));
                    }
                    text.push(c);
                }
                // The sign for a currency that is not known, or its code.
                '\u{a4}' if next == Some('\u{a4}') => {
                    chars.next();
                    text.push_str("XXX");
                }
                c => text.push(c),
            }
        }
        if quoted { Err(malformed(pattern)) } else { Ok((out, None)) }
    }
}

fn malformed(pattern: &str) -> String {
    format!("Malformed pattern \"{pattern}\"")
}

impl Decimal {
    pub fn parse(pattern: &str) -> Result<Self, String> {
        let bad = || malformed(pattern);
        let (first, rest) = Affixed::parse(pattern, pattern)?;
        let (whole, fraction) = first.digits.split_once('.').unwrap_or((&first.digits, ""));
        // Digits that must be there stand next to the point.
        let plain = whole.replace(',', "");
        let must = plain.trim_start_matches('#');
        let least = fraction.trim_end_matches('#');
        if [&plain, fraction].concat().trim_start_matches('#').contains("#0") {
            return Err(format!("Unexpected '0' in pattern \"{pattern}\""));
        }
        if must.contains('#')
            || least.contains(|c| c != '0')
            || fraction.contains(',')
            || whole.ends_with(',')
        {
            return Err(bad());
        }
        let count = |text: &str| text.len().min(MAX_DIGITS);
        let shows_point = first.digits.contains('.');
        let (mut whole_least, mut fraction_least) = (count(must), count(least));
        // Without a `0` anywhere one digit next to the point is meant to be
        // there.
        if shows_point && must.is_empty() && least.is_empty() {
            match plain.is_empty() && !fraction.is_empty() {
                true => fraction_least = 1,
                false => whole_least = 1,
            }
        }
        let mut negative = None;
        if let Some(rest) = rest {
            let (second, more) = Affixed::parse(rest, pattern)?;
            if more.is_some() {
                return Err(format!("Unquoted special character ';' in pattern \"{pattern}\""));
            }
            // Only its texts count, if it tells the numbers apart.
            negative = Some((second.before, second.after)).filter(|(before, after)| {
                !second.digits.is_empty() && (*before != first.before || *after != first.after)
            });
        }
        let mut out = Self {
            negative: negative.unwrap_or_else(|| (format!("-{}", first.before), first.after.clone())),
            positive: (first.before, first.after),
            whole: whole_least,
            group: whole.rfind(',').map_or(0, |at| whole.len() - at - 1),
            fraction: (fraction_least, count(fraction)),
            shows_point: shows_point && fraction.is_empty(),
            scale: first.scale.unwrap_or(1),
            exponent: first
                .exponent
                .map(|least| Exponent { least: least.min(MAX_DIGITS), whole: count(&plain) }),
        };
        if pattern.is_empty() {
            (out.group, out.fraction.1) = (3, MAX_DIGITS);
        }
        Ok(out)
    }

    pub fn write(&self, number: f64) -> String {
        if number.is_nan() {
            return "NaN".into();
        }
        let magnitude = number.abs() * f64::from(self.scale);
        let digits = match magnitude.is_finite() {
            true => self.digits(magnitude, magnitude == 0.0),
            false => "∞".into(),
        };
        // What rounds to zero keeps its sign.
        self.dress(&digits, number.is_sign_negative())
    }

    /// Writes a whole number without going through a fraction, which would
    /// lose digits of a big one.
    pub fn write_whole(&self, number: i128) -> String {
        match number.unsigned_abs().checked_mul(self.scale.into()) {
            Some(magnitude) => self.dress(&self.digits(magnitude, magnitude == 0), number < 0),
            None => self.write(number as f64),
        }
    }

    fn digits(&self, magnitude: impl Display + LowerExp, is_zero: bool) -> String {
        if let Some(exponent) = self.exponent {
            return self.scientific(magnitude, is_zero, exponent);
        }
        // The fewest digits that tell the number from others, if they fit.
        // If not, the exact value is rounded, ties to even.
        let mut digits = magnitude.to_string();
        if digits.split_once('.').is_some_and(|(_, fraction)| fraction.len() > self.fraction.1) {
            digits = format!("{magnitude:.*}", self.fraction.1);
        }
        let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
        self.join(whole, fraction)
    }

    fn join(&self, whole: &str, fraction: &str) -> String {
        let whole = whole.trim_start_matches('0');
        let mut fraction = fraction.trim_end_matches('0').to_string();
        while fraction.len() < self.fraction.0 {
            fraction.push('0');
        }
        let mut padded = "0".repeat(self.whole.saturating_sub(whole.len()));
        padded.push_str(whole);
        if padded.is_empty() && fraction.is_empty() {
            padded.push('0');
        }
        let mut out = String::with_capacity(padded.len() + fraction.len() + 1);
        for (at, digit) in padded.chars().enumerate() {
            if self.group > 0 && at > 0 && (padded.len() - at).is_multiple_of(self.group) {
                out.push(',');
            }
            out.push(digit);
        }
        if !fraction.is_empty() || self.shows_point {
            out.push('.');
        }
        out.push_str(&fraction);
        out
    }

    fn scientific(&self, magnitude: impl LowerExp, is_zero: bool, exponent: Exponent) -> String {
        let most = (exponent.whole + self.fraction.1).max(1);
        // As above: the fewest digits if they fit.
        let mut text = format!("{magnitude:e}");
        if text.bytes().take_while(|b| *b != b'e').filter(u8::is_ascii_digit).count() > most {
            text = format!("{magnitude:.*e}", most - 1);
        }
        let (digits, power) = text.split_once('e').unwrap_or((&text, "0"));
        let digits = digits.replace('.', "");
        let digits = digits.trim_end_matches('0');
        // Where the point is, counted from before the first digit.
        let point = if is_zero { 0 } else { power.parse::<i64>().unwrap_or(0) + 1 };
        let steps = exponent.whole as i64;
        let (whole, power) = match steps > 1 && exponent.whole > self.whole {
            true => (1, (point - 1).div_euclid(steps) * steps),
            false => (self.whole, point - self.whole as i64),
        };
        let (before, power) = match is_zero {
            true => (whole, 0),
            false => ((point - power) as usize, power),
        };
        let length = digits.len().max(before).max(whole + self.fraction.0);
        let padded = format!("{digits:0<length$}");
        let (before, after) = padded.split_at(before);
        let point = if after.is_empty() { "" } else { "." };
        let sign = if power < 0 { "-" } else { "" };
        format!("{before}{point}{after}E{sign}{:0least$}", power.abs(), least = exponent.least)
    }

    fn dress(&self, digits: &str, negative: bool) -> String {
        let (before, after) = if negative { &self.negative } else { &self.positive };
        format!("{before}{digits}{after}")
    }

    /// Reads a number written like this, or a plain one.
    pub fn read(&self, text: &str) -> Option<f64> {
        let strip = |(before, after): &(String, String)| {
            text.strip_prefix(before.as_str())?.strip_suffix(after.as_str()).map(str::to_string)
        };
        let (digits, sign) = match (strip(&self.positive), strip(&self.negative)) {
            (_, Some(digits)) if !self.negative.0.is_empty() => (digits, -1.0),
            (Some(digits), _) => (digits, 1.0),
            _ => (text.to_string(), 1.0),
        };
        let digits = digits.replace(',', "");
        let plain = digits.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'E'));
        digits.parse::<f64>().ok().filter(|_| plain).map(|n| sign * n / f64::from(self.scale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answers are those of Elasticsearch 9.6.
    #[test]
    fn numbers_as_java_writes_them() {
        let numbers = [0.5, -0.0, 1.0 / 3.0, 1234567.891, -1234567.891, 1e20, 0.000123456];
        for (pattern, texts) in [
            ("#.##", ["0.5", "-0", "0.33", "1234567.89", "-1234567.89", "100000000000000000000", "0"]),
            (".##", [".5", "-.0", ".33", "1234567.89", "-1234567.89", "100000000000000000000.0", ".0"]),
            (".00", [".50", "-.00", ".33", "1234567.89", "-1234567.89", "100000000000000000000.00", ".00"]),
            (
                "#,###.",
                ["0.", "-0.", "0.", "1,234,568.", "-1,234,568.", "100,000,000,000,000,000,000.", "0."],
            ),
            (
                "#,##0.####################",
                [
                    "0.5",
                    "-0",
                    "0.3333333333333333",
                    "1,234,567.891",
                    "-1,234,567.891",
                    "100,000,000,000,000,000,000",
                    "0.000123456",
                ],
            ),
            (
                "0.0‰",
                [
                    "500.0‰",
                    "-0.0‰",
                    "333.3‰",
                    "1234567891.0‰",
                    "-1234567891.0‰",
                    "100000000000000000000000.0‰",
                    "0.1‰",
                ],
            ),
            ("0.0;0.0", ["0.5", "-0.0", "0.3", "1234567.9", "-1234567.9", "100000000000000000000.0", "0.0"]),
            ("0;(0)", ["0", "(0)", "0", "1234568", "(1234568)", "100000000000000000000", "0"]),
            (
                "#,##0.00;'neg' #",
                [
                    "0.50",
                    "neg 0.00",
                    "0.33",
                    "1,234,567.89",
                    "neg 1,234,567.89",
                    "100,000,000,000,000,000,000.00",
                    "0.00",
                ],
            ),
            ("0.###E0", ["5E-1", "-0E0", "3.333E-1", "1.235E6", "-1.235E6", "1E20", "1.235E-4"]),
            ("00.##E0", ["50E-2", "-00E0", "33.33E-2", "12.35E5", "-12.35E5", "10E19", "12.35E-5"]),
            ("##0.##E0", ["500E-3", "-0E0", "333.33E-3", "1.2346E6", "-1.2346E6", "100E18", "123.46E-6"]),
            ("###0E00", ["5000E-04", "-0E00", "3333E-04", "123.5E04", "-123.5E04", "1E20", "1.235E-04"]),
            ("#E0", [".5E0", "-E0", ".3E0", ".1E7", "-.1E7", ".1E21", ".1E-3"]),
            (".00E0", [".50E0", "-.00E0", ".33E0", ".12E7", "-.12E7", ".10E21", ".12E-3"]),
            ("#,##0.0E0", ["5000E-4", "-0.0E0", "3333.3E-4", "123.46E4", "-123.46E4", "1.0E20", "1.2346E-4"]),
            (
                "0000,0",
                [
                    "0,0,0,0,0",
                    "-0,0,0,0,0",
                    "0,0,0,0,0",
                    "1,2,3,4,5,6,8",
                    "-1,2,3,4,5,6,8",
                    "1,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0",
                    "0,0,0,0,0",
                ],
            ),
            ("'#'0", ["#0", "-#0", "#0", "#1234568", "-#1234568", "#100000000000000000000", "#0"]),
            ("0a0", ["00a", "-00a", "00a", "1234568a", "-1234568a", "100000000000000000000a", "00a"]),
            (
                "abc",
                ["abc0", "-abc0", "abc0", "abc1234568", "-abc1234568", "abc100000000000000000000", "abc0"],
            ),
            (
                "¤#,##0.00",
                [
                    "¤0.50",
                    "-¤0.00",
                    "¤0.33",
                    "¤1,234,567.89",
                    "-¤1,234,567.89",
                    "¤100,000,000,000,000,000,000.00",
                    "¤0.00",
                ],
            ),
            (
                "$ #,##0.00 USD",
                [
                    "$ 0.50 USD",
                    "-$ 0.00 USD",
                    "$ 0.33 USD",
                    "$ 1,234,567.89 USD",
                    "-$ 1,234,567.89 USD",
                    "$ 100,000,000,000,000,000,000.00 USD",
                    "$ 0.00 USD",
                ],
            ),
        ] {
            let decimal = Decimal::parse(pattern).unwrap();
            assert_eq!(numbers.map(|number| decimal.write(number)), texts, "{pattern}");
        }
        for (pattern, number, text) in [
            ("0.0", 0.25, "0.2"),
            ("0.0", 0.35, "0.3"),
            ("#.##", 1e23, "100000000000000000000000"),
            ("0.####################E0", 0.1, "1E-1"),
            ("", 1234567.891, "1,234,567.891"),
            ("", 0.10000000149011612, ".10000000149011612"),
        ] {
            assert_eq!(Decimal::parse(pattern).unwrap().write(number), text, "{pattern} of {number}");
        }
        for (pattern, number, text) in [
            ("#,##0.00", i64::MAX, "9,223,372,036,854,775,807.00"),
            ("$#", -9_007_199_254_740_993, "-$9007199254740993"),
            ("#%", i64::MAX, "922337203685477580700%"),
            ("##0.#####E0", -9_007_199_254_740_993, "-9.0071993E15"),
        ] {
            assert_eq!(Decimal::parse(pattern).unwrap().write_whole(number.into()), text, "{pattern}");
        }
    }

    #[test]
    fn what_is_no_pattern() {
        for (pattern, why) in [
            ("0#", "Malformed pattern"),
            ("0#0", "Unexpected '0'"),
            ("0.#0", "Unexpected '0'"),
            ("#,", "Malformed pattern"),
            ("0.0,0", "Malformed pattern"),
            ("0'", "Malformed pattern"),
            ("0.0.0", "Multiple decimal separators"),
            ("0E#", "Malformed exponential pattern"),
            ("0%%", "Too many percent/per mille characters"),
            ("0;0;0", "Unquoted special character ';'"),
        ] {
            let told = Decimal::parse(pattern).unwrap_err();
            assert!(told.starts_with(why) && told.ends_with(&format!("pattern \"{pattern}\"")), "{told}");
        }
    }

    #[test]
    fn reads_what_it_writes() {
        for (pattern, number) in [("$#,##0.00", 1234.5), ("0.0 'kg'", -3.5), ("0%", 0.25), ("0", 12.0)] {
            let decimal = Decimal::parse(pattern).unwrap();
            assert_eq!(decimal.read(&decimal.write(number)), Some(number), "{pattern}");
        }
        assert_eq!(Decimal::parse("0.0").unwrap().read("inf"), None);
    }
}
