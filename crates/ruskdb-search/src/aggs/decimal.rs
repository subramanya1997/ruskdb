//! Number formats such as `#,##0.00`, in the notation of Java's
//! `DecimalFormat`.

/// A number format.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decimal {
    pattern: String,
    positive: (String, String),
    negative: (String, String),
    /// Least number of digits before the point.
    whole: usize,
    /// Digits between two separators, or none.
    group: usize,
    /// Least and greatest number of digits after the point.
    fraction: (usize, usize),
    /// 100 for percent, 1000 for per mille.
    scale: f64,
    /// Least number of digits of an exponent, if one is written.
    exponent: Option<usize>,
}

/// More digits than any number has. Counts in a pattern are cut to this.
const MAX_DIGITS: usize = 340;

/// What a part of a pattern is made of: text before, digits, text after.
fn affixes(part: &str) -> Result<(String, String, String), String> {
    let (mut before, mut digits, mut after) = (String::new(), String::new(), String::new());
    let mut quoted = false;
    let mut chars = part.chars().peekable();
    while let Some(c) = chars.next() {
        let more = after.is_empty();
        let text = if digits.is_empty() { &mut before } else { &mut after };
        match c {
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                text.push('\'');
            }
            '\'' => quoted = !quoted,
            c if quoted => text.push(c),
            '#' | '0' | ',' | '.' if more => digits.push(c),
            'E' if more && !digits.is_empty() && chars.peek() == Some(&'0') => digits.push(c),
            '#' | '0' | ',' | '.' => {
                return Err(format!("Malformed pattern \"{part}\""));
            }
            '¤' => text.push('$'),
            c => text.push(c),
        }
    }
    if quoted {
        return Err(format!("Unquoted special character in pattern \"{part}\""));
    }
    Ok((before, digits, after))
}

impl Decimal {
    pub fn parse(pattern: &str) -> Result<Self, String> {
        let bad = || format!("Malformed pattern \"{pattern}\"");
        let mut quoted = false;
        let split = pattern.char_indices().find(|(_, c)| {
            quoted ^= *c == '\'';
            *c == ';' && !quoted
        });
        let (first, second) = match split {
            Some((at, _)) => (&pattern[..at], Some(&pattern[at + 1..])),
            None => (pattern, None),
        };
        let (before, digits, after) = affixes(first)?;
        if digits.is_empty() && !first.is_empty() {
            return Err(bad());
        }
        let (digits, exponent) = match digits.split_once('E') {
            Some((digits, zeros)) if zeros.bytes().all(|b| b == b'0') => (digits, Some(zeros.len())),
            Some(_) => return Err(bad()),
            None => (digits.as_str(), None),
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        // Digits that must be there stand next to the point.
        let plain = whole.replace(',', "");
        let must = plain.trim_start_matches('#');
        let least = fraction.trim_end_matches('#');
        if must.contains('#')
            || least.contains(|c| c != '0')
            || fraction.contains(',')
            || whole.ends_with(',')
        {
            return Err(bad());
        }
        let count = |text: &str| text.len().min(MAX_DIGITS);
        let scale = |text: &str| match () {
            () if text.contains('%') => 100.0,
            () if text.contains('‰') => 1000.0,
            () => 1.0,
        };
        let negative = match second {
            Some(part) => {
                let (before, _, after) = affixes(part)?;
                (before, after)
            }
            None => (format!("-{before}"), after.clone()),
        };
        // `#.##` writes a half as `.5`.
        let whole_digits = if digits.is_empty() { 1 } else { count(must) };
        Ok(Self {
            pattern: pattern.to_string(),
            scale: scale(&before) * scale(&after),
            positive: (before, after),
            negative,
            whole: whole_digits,
            group: whole.rfind(',').map_or(0, |at| whole.len() - at - 1),
            fraction: if digits.is_empty() { (0, 3) } else { (count(least), count(fraction)) },
            exponent,
        })
    }

    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    pub fn write(&self, number: f64) -> String {
        if number.is_nan() {
            return "NaN".into();
        }
        let magnitude = number.abs() * self.scale;
        if magnitude.is_infinite() {
            return self.dress("∞", number < 0.0);
        }
        if let Some(least) = self.exponent {
            return self.dress(&self.scientific(magnitude, least), number < 0.0);
        }
        // Rust rounds the exact value, ties to even, as Java does.
        let digits = format!("{magnitude:.*}", self.fraction.1);
        let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
        // What rounds to zero has no sign, unless it had one as zero.
        let text = self.join(whole, fraction);
        self.dress(&text, number.is_sign_negative())
    }

    /// Writes a whole number without going through a fraction, which would
    /// lose digits of a big one.
    pub fn write_whole(&self, number: i128) -> String {
        if self.scale != 1.0 || self.exponent.is_some() {
            return self.write(number as f64);
        }
        self.dress(&self.join(&number.unsigned_abs().to_string(), ""), number < 0)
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
        if !fraction.is_empty() {
            out.push('.');
            out.push_str(&fraction);
        }
        out
    }

    fn scientific(&self, magnitude: f64, least: usize) -> String {
        let whole = self.whole.max(1);
        let text = format!("{magnitude:.*e}", whole - 1 + self.fraction.1);
        let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        let digits = digits.replace('.', "");
        let (before, after) = digits.split_at(whole.min(digits.len()));
        let exponent = match magnitude {
            0.0 => 0,
            _ => exponent.parse::<i64>().unwrap_or(0) - (whole as i64 - 1),
        };
        let sign = if exponent < 0 { "-" } else { "" };
        format!("{}E{sign}{:0least$}", self.join(before, after), exponent.abs())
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
        digits.parse::<f64>().ok().filter(|_| plain).map(|n| sign * n / self.scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_java_writes_them() {
        for (pattern, number, text) in [
            ("0.00", 1.0, "1.00"),
            ("0000.0", 7.0, "0007.0"),
            ("#,##0.##", 1234567.891, "1,234,567.89"),
            ("#.##", 0.5, ".5"),
            ("#", 0.0, "0"),
            ("0.0", 0.25, "0.2"),
            ("0.0", 0.35, "0.3"),
            ("$#,##0.00;($#,##0.00)", -1234.5, "($1,234.50)"),
            ("0%", 0.256, "26%"),
            ("0.00E0", 12345.0, "1.23E4"),
            ("'#'#", 5.0, "#5"),
            ("0.0 'kg'", -3.25, "-3.2 kg"),
        ] {
            assert_eq!(Decimal::parse(pattern).unwrap().write(number), text, "{pattern} of {number}");
        }
        assert_eq!(Decimal::parse("#,###").unwrap().write_whole((1 << 53) + 1), "9,007,199,254,740,993");
        assert!(Decimal::parse("0#0").is_err());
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
