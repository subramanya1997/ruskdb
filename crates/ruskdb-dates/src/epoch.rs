//! Times written as the number of milliseconds or seconds since 1970.

use crate::DateError;
use crate::civil::{self, DAY, Date, FIRST_DAY, LAST_DAY};

/// A unit of time: its nanoseconds, and how many digits they have.
#[derive(Clone, Copy)]
pub(crate) struct Unit {
    nanos: i64,
    digits: usize,
}

pub(crate) const MILLIS: Unit = Unit { nanos: 1_000_000, digits: 6 };
pub(crate) const SECONDS: Unit = Unit { nanos: 1_000_000_000, digits: 9 };

/// Reads a number that may have a fraction. With `round_up`, one without
/// is the last nanosecond of its unit.
pub(crate) fn read(text: &str, unit: Unit, round_up: bool) -> Option<i128> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, fraction) = match digits.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (digits, None),
    };
    if whole.is_empty() || whole.len() > 19 || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole = i128::from(whole.parse::<i64>().ok()?) * i128::from(unit.nanos);
    let whole = if negative { -whole } else { whole };
    let nanos = match fraction {
        None if round_up => whole + i128::from(unit.nanos - 1),
        None | Some("") => whole,
        Some(fraction) => {
            if fraction.len() > unit.digits || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let scale = 10i128.pow((unit.digits - fraction.len()) as u32);
            let part = i128::from(fraction.parse::<i64>().ok()?) * scale;
            if negative { whole - part } else { whole + part }
        }
    };
    split(nanos).map(|_| nanos)
}

pub(crate) fn write(nanos: i128, unit: Unit, out: &mut String) {
    let size = i128::from(unit.nanos);
    // The sign belongs to the whole number: a quarter before zero is -0.25.
    let (whole, rest) = (nanos.unsigned_abs() / size as u128, nanos.unsigned_abs() % size as u128);
    if nanos < 0 {
        out.push('-');
    }
    out.push_str(&whole.to_string());
    if rest > 0 {
        let digits = format!("{rest:0width$}", width = unit.digits);
        out.push('.');
        out.push_str(digits.trim_end_matches('0'));
    }
}

/// What a `date` field stores: milliseconds since the epoch.
pub fn to_millis(nanos: i128) -> Result<i64, DateError> {
    i64::try_from(nanos.div_euclid(1_000_000)).map_err(|_| {
        let direction = if nanos > 0 { "future" } else { "past" };
        let reason = format!("too far in the {direction} to be represented in a long milliseconds variable");
        DateError::new(format!("date[{}] is {reason}", iso(nanos)))
    })
}

/// What a `date_nanos` field stores: nanoseconds since the epoch, which
/// begin in 1970 and end in 2262.
pub fn to_nanos(nanos: i128) -> Result<i64, DateError> {
    let range = if nanos < 0 { "before the epoch in 1970" } else { "after 2262-04-11T23:47:16.854775807" };
    i64::try_from(nanos).ok().filter(|&nanos| nanos >= 0).ok_or_else(|| {
        let reason = "cannot be stored in nanosecond resolution";
        DateError::new(format!("date[{}] is {range} and {reason}", iso(nanos)))
    })
}

/// A moment in UTC, with as many groups of three digits after the second
/// as it needs.
fn iso(nanos: i128) -> String {
    let Some((seconds, nano)) = split(nanos) else { return nanos.to_string() };
    let Date { year, month, day } = civil::date(seconds.div_euclid(DAY));
    let second = seconds.rem_euclid(DAY);
    let (hour, minute, second) = (second / 3600, second / 60 % 60, second % 60);
    let sign = match year {
        ..0 => "-",
        10_000.. => "+",
        _ => "",
    };
    let year = year.abs();
    let fraction = match nano {
        0 => String::new(),
        _ if nano % 1_000_000 == 0 => format!(".{:03}", nano / 1_000_000),
        _ if nano % 1000 == 0 => format!(".{:06}", nano / 1000),
        _ => format!(".{nano:09}"),
    };
    format!("{sign}{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{fraction}Z")
}

/// Seconds and nanoseconds of a moment, unless its year is out of range.
pub(crate) fn split(nanos: i128) -> Option<(i64, i64)> {
    const SECOND: i64 = 1_000_000_000;
    // Dividing 64 bits is a lot faster, and enough for the next centuries.
    let (seconds, nano) = match i64::try_from(nanos) {
        Ok(nanos) => (nanos.div_euclid(SECOND), nanos.rem_euclid(SECOND)),
        Err(_) => {
            let seconds = i64::try_from(nanos.div_euclid(SECOND.into())).ok()?;
            (seconds, nanos.rem_euclid(SECOND.into()) as i64)
        }
    };
    (FIRST_DAY * DAY..(LAST_DAY + 1) * DAY).contains(&seconds).then_some((seconds, nano))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_refuses_what_it_cannot_store() {
        let error = |stored: Result<i64, DateError>| stored.unwrap_err().to_string();
        assert_eq!(to_millis(-1), Ok(-1));
        assert_eq!(
            error(to_millis((i128::from(i64::MAX) + 1) * 1_000_000)),
            "date[+292278994-08-17T07:12:55.808Z] is too far in the future to be represented in a long \
             milliseconds variable"
        );
        assert_eq!(to_nanos(i64::MAX.into()), Ok(i64::MAX));
        assert_eq!(
            error(to_nanos(-1)),
            "date[1969-12-31T23:59:59.999999999Z] is before the epoch in 1970 and cannot be stored in \
             nanosecond resolution"
        );
    }
}
