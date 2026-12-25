//! ISO 8601 text, read byte by byte. The default format is one of these,
//! and is read for every document, so this does not go through a pattern.

use crate::civil;
use crate::resolve::{self, LAST_NANO, Local, Place, Refusal};
use crate::zone::{TimeZone, offset};

/// How far a text goes into detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Part {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Fraction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Zone {
    None,
    Optional,
    Required,
}

/// Which texts a format takes, from the part that has to be there to the
/// last one that may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Iso {
    pub from: Part,
    pub to: Part,
    pub zone: Zone,
    /// Whether a comma may stand before the fraction.
    pub comma: bool,
    /// Whether a time needs its seconds.
    pub whole_time: bool,
    /// What stands between the date and the time.
    pub separator: u8,
}

impl Iso {
    pub const fn new(from: Part, to: Part, zone: Zone) -> Iso {
        Iso { from, to, zone, comma: false, whole_time: false, separator: b'T' }
    }

    /// `strict_date_optional_time`.
    pub const DEFAULT: Iso = Iso { comma: true, ..Iso::new(Part::Year, Part::Fraction, Zone::Optional) };

    /// With `round_up`, missing parts of the time are the last ones
    /// possible instead of the first.
    #[inline]
    pub fn parse(self, text: &str, round_up: bool) -> Result<Local, Refusal> {
        self.read(text.as_bytes(), round_up).ok_or_else(|| self.refusal(text))
    }

    /// The moment of a text with a whole date and time and an offset, such as
    /// `2024-02-03T01:02:03.456Z`. Nearly every text that is indexed looks
    /// like that. `None` only means that this is for `parse` to decide.
    #[inline]
    pub fn whole(self, text: &str) -> Option<i128> {
        let (head, rest) = text.as_bytes().split_first_chunk::<19>()?;
        if self.from > Part::Second || self.to < Part::Fraction || self.zone == Zone::None {
            return None;
        }
        let [a, b, date @ .., separator, _, _, _, _, _, _, _, _] = head;
        let [.., h, i, colon, j, k, second_colon, l, m] = head;
        let century = two(*a, *b)? as u32;
        let [year, month, day] = three(*date, *b"00-00-00")?;
        let [hour, minute, second] = three([*h, *i, *colon, *j, *k, *second_colon, *l, *m], *b"00:00:00")?;
        let year = century * 100 + year;
        // Later days are not in every month.
        let is_day = (1..=12).contains(&month) && ((1..=28).contains(&day) || is_day(year, month, day));
        if *separator != self.separator || !is_day || hour >= 24 || minute >= 60 || second >= 60 {
            return None;
        }
        let (nano, rest) = match rest {
            [b'.', digits @ ..] => fraction(digits)?,
            _ => (0, rest),
        };
        let offset = if rest == b"Z" { 0 } else { numeric_offset(rest)? };
        let second = i64::from(hour * 3600 + minute * 60 + second) - i64::from(offset);
        let seconds = i64::from(civil::days_of_common_era(year, month, day)) * civil::DAY + second;
        Some(i128::from(seconds) * 1_000_000_000 + i128::from(nano))
    }

    /// Why a text is no date. One with a day that does not exist gets a
    /// reason of its own.
    #[cold]
    fn refusal(self, text: &str) -> Refusal {
        let digits = text.strip_prefix('-').unwrap_or(text).as_bytes();
        let part = |at: usize| digits.get(at..at + 2).and_then(|d| two(d[0], d[1]));
        let (Some(b'-'), Some(month), day) = (digits.get(4), part(5), part(8)) else {
            return Refusal::Mismatch;
        };
        if month > 12 || day.is_some_and(|day| day > 31) {
            return Refusal::Mismatch;
        }
        // Whether everything but the date is right shows with a date that
        // exists.
        let sign = text.len() - digits.len();
        let mut fixed = text.as_bytes().to_vec();
        for at in [5, 8] {
            if let Some(d) = fixed.get_mut(sign + at..sign + at + 2) {
                d.copy_from_slice(b"01");
            }
        }
        if self.read(&fixed, false).is_none() {
            return Refusal::Mismatch;
        }
        let year = part(0).zip(part(2)).map_or(0, |(a, b)| a * 100 + b);
        let year = if sign == 1 { -year } else { year };
        resolve::date(year, month, day.unwrap_or(1)).err().unwrap_or(Refusal::Mismatch)
    }

    #[inline]
    fn read(self, text: &[u8], round_up: bool) -> Option<Local> {
        let (negative, digits) = match text {
            [b'-', rest @ ..] => (true, rest),
            _ => (false, text),
        };
        // Most texts have a full date, so that is read in one go.
        let (part, year, month, day, rest) = match digits {
            [a, b, c, d, b'-', e, f, b'-', g, h, rest @ ..] => {
                (Part::Day, year(*a, *b, *c, *d)?, two(*e, *f)?, two(*g, *h)?, rest)
            }
            [a, b, c, d, b'-', e, f] => (Part::Month, year(*a, *b, *c, *d)?, two(*e, *f)?, 1, &[][..]),
            [a, b, c, d] => (Part::Year, year(*a, *b, *c, *d)?, 1, 1, &[][..]),
            _ => return None,
        };
        let year = if negative { -year } else { year };
        if !(1..=12).contains(&month) || day < 1 || (day > 28 && day > civil::month_length(year, month)) {
            return None;
        }
        let days = civil::days(year, month, day);
        let fits = |part: Part| self.from <= part && part <= self.to;
        let last = |last: i64| if round_up { last } else { 0 };
        let Some((separator, time)) = rest.split_first() else {
            if !fits(part) || self.zone == Zone::Required {
                return None;
            }
            let second = last(civil::DAY - 1);
            return Some(Local { days, second, nano: last(LAST_NANO), place: Place::Unstated });
        };
        if *separator != self.separator {
            return None;
        }
        if time.is_empty() {
            // A `T` alone is allowed where a time is.
            let allowed = fits(Part::Day) && self.to >= Part::Hour && !self.whole_time;
            let (second, nano) = (last(civil::DAY - 1), last(LAST_NANO));
            return allowed.then_some(Local { days, second, nano, place: Place::Unstated });
        }
        let (part, second, nano, rest) = self.time(time, round_up)?;
        if !fits(part) || (self.whole_time && part < Part::Second) {
            return None;
        }
        let place = match (rest, self.zone) {
            ([], Zone::None | Zone::Optional) => Place::Unstated,
            (_, Zone::None) | ([], Zone::Required) => return None,
            (b"Z", _) => Place::Offset(0),
            (rest, _) => place(rest)?,
        };
        Some(Local { days, second, nano, place })
    }

    /// Its last part, the second of the day, the nanosecond and what is
    /// left of the text.
    fn time(self, text: &[u8], round_up: bool) -> Option<(Part, i64, i64, &[u8])> {
        let last = |last: i64| if round_up { last } else { 0 };
        let up_to = |n: i64, limit: i64| (n < limit).then_some(n);
        let [a, b, rest @ ..] = text else { return None };
        let hour = up_to(two(*a, *b)?, 24)? * 3600;
        let [b':', a, b, rest @ ..] = rest else {
            return Some((Part::Hour, hour + last(3599), last(LAST_NANO), rest));
        };
        let minute = hour + up_to(two(*a, *b)?, 60)? * 60;
        let [b':', a, b, rest @ ..] = rest else {
            return Some((Part::Minute, minute + last(59), last(LAST_NANO), rest));
        };
        let second = minute + up_to(two(*a, *b)?, 60)?;
        let digits = match rest {
            [b'.', digits @ ..] => digits,
            [b',', digits @ ..] if self.comma => digits,
            _ => return Some((Part::Second, second, last(LAST_NANO), rest)),
        };
        fraction(digits).map(|(nano, rest)| (Part::Fraction, second, nano, rest))
    }
}

/// Three numbers of two digits, given how the text looks if all are zero.
/// It takes the eight bytes as one number, which is a lot quicker than
/// looking at each.
#[inline]
fn three(text: [u8; 8], zeros: [u8; 8]) -> Option<[u32; 3]> {
    // What is left of a digit is its value, and of a separator nothing.
    let values = u64::from_le_bytes(text) ^ u64::from_le_bytes(zeros);
    // Adding this sets the high bit of a byte that is more than 9, or more
    // than 0 for a separator.
    let too_much = values.wrapping_add(0x7676_7f76_767f_7676);
    if (values | too_much) & 0x8080_8080_8080_8080 != 0 {
        return None;
    }
    // Each first digit is in the byte below its second one.
    let [a, _, _, b, _, _, c, _] = (values * 10 + (values >> 8)).to_le_bytes();
    Some([a.into(), b.into(), c.into()])
}

fn is_day(year: u32, month: u32, day: u32) -> bool {
    day >= 1 && i64::from(day) <= civil::month_length(year.into(), month.into())
}

/// Up to nine digits after a decimal point as nanoseconds, and what is left.
#[inline]
fn fraction(digits: &[u8]) -> Option<(i64, &[u8])> {
    const SCALE: [i64; 10] = [0, 100_000_000, 10_000_000, 1_000_000, 100_000, 10_000, 1000, 100, 10, 1];
    // Mostly there are three.
    if let [a @ b'0'..=b'9', b @ b'0'..=b'9', c @ b'0'..=b'9', rest @ ..] = digits
        && !rest.first().is_some_and(u8::is_ascii_digit)
    {
        let milli = i64::from(a - b'0') * 100 + i64::from(b - b'0') * 10 + i64::from(c - b'0');
        return Some((milli * SCALE[3], rest));
    }
    let count = digits.iter().take(9).take_while(|b| b.is_ascii_digit()).count();
    let nano = digits[..count].iter().fold(0, |nano, b| nano * 10 + i64::from(b - b'0'));
    (count > 0).then(|| (nano * SCALE[count], &digits[count..]))
}

fn two(a: u8, b: u8) -> Option<i64> {
    let (a, b) = (a.wrapping_sub(b'0'), b.wrapping_sub(b'0'));
    (a < 10 && b < 10).then_some(i64::from(a) * 10 + i64::from(b))
}

fn year(a: u8, b: u8, c: u8, d: u8) -> Option<i64> {
    Some(two(a, b)? * 100 + two(c, d)?)
}

/// An offset from UTC or the ID of a zone.
fn place(text: &[u8]) -> Option<Place> {
    if let [b'+' | b'-', ..] = text {
        return numeric_offset(text).map(Place::Offset);
    }
    Some(Place::Zone(TimeZone::parse(std::str::from_utf8(text).ok()?).ok()?))
}

/// `+01`, `+0100` or `+01:00`, with seconds if need be.
#[inline]
fn numeric_offset(text: &[u8]) -> Option<i32> {
    let (sign @ (b'+' | b'-'), digits) = text.split_first()? else { return None };
    let (h, m, s) = match *digits {
        [a, b, b':', c, d] | [a, b, c, d] => (two(a, b)?, two(c, d)?, 0),
        [a, b] => (two(a, b)?, 0, 0),
        [a, b, c, d, e, f] | [a, b, b':', c, d, b':', e, f] => (two(a, b)?, two(c, d)?, two(e, f)?),
        _ => return None,
    };
    offset(*sign == b'-', h as i32, m as i32, s as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nanos(text: &str) -> Option<i128> {
        Iso::DEFAULT.parse(text, false).ok().map(|local| local.instant(None))
    }

    #[test]
    fn a_date_may_stop_at_any_part() {
        let day = 1_706_918_400_000_000_000;
        assert_eq!(nanos("2024-02-03"), Some(day));
        assert_eq!(nanos("2024-02-03T"), Some(day));
        assert_eq!(nanos("2024-02-03T01"), Some(day + 3600 * 1_000_000_000));
        assert_eq!(nanos("2024-02-03T01:00:00,5+01"), Some(day + 500_000_000));
        assert_eq!(nanos("2024-02-03T00:00:00.000000001Z"), Some(day + 1));
    }

    #[test]
    fn what_is_no_date_is_refused() {
        for text in [
            "",
            "-",
            "2024-",
            "2024-13",
            "2023-02-29",
            "2024-02-03 01:00",
            "2024-02-03T24:00",
            "2024-02-03T01:00:00.",
        ] {
            assert_eq!(nanos(text), None, "{text}");
        }
    }
}
