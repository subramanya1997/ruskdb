//! Lengths with the unit they are given in, such as `12km`.

/// Units with all their names. Where one name ends in another, the longer
/// one comes first.
const UNITS: [(f64, &[&str]); 9] = [
    (1852.0, &["nauticalmiles", "nmi", "NM"]),
    (1000.0, &["kilometers", "km"]),
    (0.001, &["millimeters", "mm"]),
    (0.01, &["centimeters", "cm"]),
    (1609.344, &["miles", "mi"]),
    (0.9144, &["yards", "yd"]),
    (0.3048, &["feet", "ft"]),
    (0.0254, &["inch", "in"]),
    (1.0, &["meters", "m"]),
];

/// The metres in one of a unit.
pub fn metres_in(unit: &str) -> Option<f64> {
    UNITS.iter().find(|(_, names)| names.contains(&unit)).map(|(metres, _)| *metres)
}

/// The metres in a length, which has so many in each if it names no unit.
/// What is wrong is the text that is no number.
pub fn metres_of(text: &str, metres_in_each: f64) -> Result<f64, String> {
    let named = UNITS
        .iter()
        .find_map(|(metres, names)| names.iter().find_map(|name| Some((text.strip_suffix(name)?, *metres))));
    let (number, metres) = named.unwrap_or((text, metres_in_each));
    match number.trim().parse::<f64>() {
        Ok(number) if number.is_finite() => Ok(number * metres),
        _ => Err(number.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_with_and_without_a_unit() {
        for (text, metres) in [
            ("12", 24.0),
            ("12km", 12_000.0),
            (" 1.5 kilometers", 1500.0),
            ("0.2e3km", 200_000.0),
            ("1nmi", 1852.0),
            ("1NM", 1852.0),
            ("2nauticalmiles", 3704.0),
            ("1mi", 1609.344),
            ("5mm", 0.005),
            ("5cm", 0.05),
            ("1in", 0.0254),
            ("1inch", 0.0254),
            ("3m", 3.0),
            ("-3m", -3.0),
        ] {
            assert_eq!(metres_of(text, 2.0), Ok(metres), "{text}");
        }
        for (text, number) in
            [("", ""), ("km", ""), ("3x", "3x"), ("3KM", "3KM"), ("1,5km", "1,5"), ("NaN", "NaN")]
        {
            assert_eq!(metres_of(text, 1.0), Err(number.to_string()), "{text}");
        }
    }
}
