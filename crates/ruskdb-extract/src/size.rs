//! Sizes such as `1.5kb`.

use ruskdb_common::Problem;

const UNITS: [(&str, u32); 11] = [
    ("kb", 1),
    ("mb", 2),
    ("gb", 3),
    ("tb", 4),
    ("pb", 5),
    ("k", 1),
    ("m", 2),
    ("g", 3),
    ("t", 4),
    ("p", 5),
    ("b", 0),
];

/// `1.5kb` as a number of bytes.
pub fn parse_bytes(text: &str) -> Result<i64, Problem> {
    let shown = format!("failed to parse setting [Ingest Field] with value [{text}]");
    let refused = |more: &str| Problem::bad("parse_exception", format!("{shown}{more}"));
    let lower = text.trim().to_lowercase();
    if lower == "0" || lower == "-1" {
        return Ok(if lower == "0" { 0 } else { -1 });
    }
    let found =
        UNITS.iter().find_map(|(unit, power)| Some((lower.strip_suffix(unit)?.trim(), *unit, *power)));
    let Some((number, unit, power)) = found else {
        return Err(refused(" as a size in bytes: unit is missing or unrecognized"));
    };
    let factor = 1i64 << (10 * power);
    if let Ok(whole) = number.parse::<i64>() {
        let outside = |what: String| {
            let cause = Problem::bad("illegal_argument_exception", format!("{what}: {whole}{unit}"));
            Err(refused(" as a size in bytes").because(cause))
        };
        if whole < 0 && !(whole == -1 && power == 0) {
            return outside("Values less than -1 bytes are not supported".to_string());
        }
        return match whole.checked_mul(factor) {
            Some(bytes) => Ok(bytes),
            None => outside(format!("Values greater than {} bytes are not supported", i64::MAX)),
        };
    }
    let decimals = number.split_once('.').map_or(0, |(_, decimals)| decimals.len());
    match number.parse::<f64>().ok().filter(|number| number.is_finite() && power > 0) {
        Some(parsed) if parsed < 0.0 => Err(refused("")),
        Some(_) if decimals > 2 => Err(Problem::bad(
            "parse_exception",
            format!("failed to parse setting [Ingest Field] with more than two decimals in value [{text}]"),
        )),
        Some(parsed) => Ok((parsed * factor as f64).ceil() as i64),
        None => {
            let why = format!("For input string: \"{number}\"");
            Err(refused("").because(Problem::bad("number_format_exception", why)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_bytes;

    #[test]
    fn sizes() {
        for (text, bytes) in
            [("1.5kb", 1536), ("3G", 3 << 30), (" 5 kb ", 5120), ("-1", -1), ("0b", 0), ("1.1kb", 1127)]
        {
            assert_eq!(parse_bytes(text).unwrap(), bytes);
        }
        for text in ["12", "", "kb", "1.5b", "-5kb", "9999999pb", "1zb", "nanb", "infkb", "-1.5kb", "1.234kb"]
        {
            assert!(parse_bytes(text).is_err(), "{text}");
        }
    }
}
