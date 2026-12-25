//! Reading a text along the items of a pattern.

use crate::Locale;
use crate::names::{self, DayPeriod};
use crate::pattern::{Field, Item, Minutes, Sign};
use crate::zone::{TimeZone, offset, two_digits};
use crate::zone_names;

/// What a text said about a date.
#[derive(Clone, Default)]
pub(crate) struct Fields {
    known: u32,
    values: [i64; Field::COUNT],
    pub zone: Option<TimeZone>,
    pub period: Option<DayPeriod>,
}

impl Fields {
    pub fn get(&self, field: Field) -> Option<i64> {
        self.has(field).then(|| self.values[field as usize])
    }

    pub fn has(&self, field: Field) -> bool {
        self.known & (1 << field as u32) != 0
    }

    /// False if the field is known to have another value.
    #[must_use]
    pub fn set(&mut self, field: Field, value: i64) -> bool {
        if let Some(known) = self.get(field) {
            return known == value;
        }
        self.known |= 1 << field as u32;
        self.values[field as usize] = value;
        true
    }

    /// Whether they say anything of the year.
    pub fn has_year(&self) -> bool {
        [Field::Year, Field::YearOfEra, Field::WeekYear, Field::JulianDay]
            .iter()
            .any(|field| self.has(*field))
    }

    pub fn take(&mut self, field: Field) -> Option<i64> {
        let value = self.get(field);
        self.known &= !(1 << field as u32);
        value
    }
}

/// Reads the whole of `text`, or nothing. Literals and the letter `Z` may
/// be in upper or lower case with `any_case`.
pub(crate) fn parse(items: &[Item], text: &str, locale: Locale, any_case: bool) -> Option<Fields> {
    let mut fields = Fields::default();
    let end = Parser { text: text.as_bytes(), locale, any_case }.items(items, 0, &mut fields)?;
    (end == text.len()).then_some(fields)
}

struct Parser<'a> {
    text: &'a [u8],
    locale: Locale,
    any_case: bool,
}

/// Each method takes the position it starts at and returns the one it got
/// to, or `None` if the text does not fit.
impl Parser<'_> {
    fn items(&self, items: &[Item], start: usize, fields: &mut Fields) -> Option<usize> {
        items.iter().try_fold(start, |at, item| self.item(item, at, fields))
    }

    fn item(&self, item: &Item, at: usize, fields: &mut Fields) -> Option<usize> {
        let rest = self.text.get(at..)?;
        match item {
            Item::Literal(literal) => {
                let found = rest.get(..literal.len())?;
                let fits = found == literal.as_bytes()
                    || (self.any_case && found.eq_ignore_ascii_case(literal.as_bytes()));
                fits.then_some(at + literal.len())
            }
            &Item::Number { field, min, max, sign, reserved } => {
                let (value, end) = number(rest, min, max, sign, reserved)?;
                fields.set(field, value).then_some(at + end)
            }
            &Item::ShortYear { field, .. } => {
                let value = i64::from(two_digits(rest, 0)?);
                fields.set(field, 2000 + value).then_some(at + 2)
            }
            &Item::Fraction { min, max, point } => {
                let (nanos, end) = fraction(rest, min, max, point)?;
                if let Some(nanos) = nanos
                    && !fields.set(Field::Nano, nanos)
                {
                    return None;
                }
                Some(at + end)
            }
            &Item::Text { field, width } => {
                let (value, end) = names::find(rest, field, width, self.locale)?;
                fields.set(field, value).then_some(at + end)
            }
            &Item::DayPeriod(width) => {
                let (period, end) = names::find_day_period(rest, width, self.locale)?;
                fields.period = Some(period);
                Some(at + end)
            }
            &Item::Offset { minutes, seconds, colon, zero } => {
                let (value, end) = read_offset(rest, minutes, seconds, colon, zero)?;
                fields.set(Field::Offset, value.into()).then_some(at + end)
            }
            &Item::LocalOffset { full } => {
                let (value, end) = local_offset(rest, full)?;
                fields.set(Field::Offset, value.into()).then_some(at + end)
            }
            Item::ZoneId if self.any_case && rest == b"z" => self.zone((TimeZone::UTC, 1), at, fields),
            Item::ZoneId => self.zone(zone_id(rest)?, at, fields),
            &Item::ZoneName { full, .. } => {
                // Whatever is longer: `EST` starts the ID `EST5EDT`.
                let name = zone_names::prefix(rest, full, self.locale);
                let id = zone_id(rest);
                let longer = |a: &(TimeZone, usize), b: &(TimeZone, usize)| a.1.cmp(&b.1);
                self.zone(id.into_iter().chain(name).max_by(longer)?, at, fields)
            }
            Item::Optional(items) => {
                let mut inner = fields.clone();
                Some(match self.items(items, at, &mut inner) {
                    Some(end) => {
                        *fields = inner;
                        end
                    }
                    None => at,
                })
            }
            Item::Either(items) => items.iter().find_map(|item| {
                let mut inner = fields.clone();
                let end = self.item(item, at, &mut inner)?;
                *fields = inner;
                Some(end)
            }),
            Item::Padded { width, item } => {
                let end = at.checked_add(*width).filter(|&end| end <= self.text.len())?;
                let spaces = self.text[at..end].iter().take_while(|&&b| b == b' ').count();
                let inner = Parser { text: &self.text[..end], ..*self };
                (inner.item(item, at + spaces, fields)? == end).then_some(end)
            }
        }
    }

    fn zone(&self, (zone, end): (TimeZone, usize), at: usize, fields: &mut Fields) -> Option<usize> {
        if fields.zone.as_ref().is_some_and(|known| *known != zone) {
            return None;
        }
        fields.zone = Some(zone);
        Some(at + end)
    }
}

fn digits(text: &[u8], limit: usize) -> usize {
    text.iter().take(limit).take_while(|b| b.is_ascii_digit()).count()
}

fn number(text: &[u8], min: usize, max: usize, sign: Sign, reserved: usize) -> Option<(i64, usize)> {
    let (signs, negative) = match (text.first()?, sign) {
        (b'-', Sign::Minus | Sign::PlusIfLong) => (1, true),
        (b'+', Sign::PlusIfLong) => (1, false),
        _ => (0, false),
    };
    let text = &text[signs..];
    let count = digits(text, max.saturating_add(reserved));
    if count < min {
        return None;
    }
    let mut count = count.saturating_sub(reserved).max(min);
    // More digits than any number has: only patterns that nothing fits ask
    // for so many.
    if count > 30 {
        return None;
    }
    let mut value = text[..count].iter().fold(0i128, |n, b| n * 10 + i128::from(b - b'0'));
    while value > i128::from(i64::MAX) {
        value /= 10;
        count -= 1;
    }
    let value = i64::try_from(value).ok()?;
    if negative {
        return (value != 0).then_some((-value, signs + count));
    }
    // The plus sign stands if, and only if, there are more digits.
    if sign == Sign::PlusIfLong && (signs == 1) != (count > min) {
        return None;
    }
    Some((value, signs + count))
}

/// The nanoseconds, if there is a fraction, and where it ends.
fn fraction(text: &[u8], min: usize, max: usize, point: Option<char>) -> Option<(Option<i64>, usize)> {
    let start = match point {
        None => 0,
        Some(point) if text.first() == Some(&(point as u8)) => 1,
        Some(_) => return (min == 0).then_some((None, 0)),
    };
    let count = digits(&text[start..], max);
    if count < min {
        return None;
    }
    let value = text[start..start + count].iter().fold(0, |n, b| n * 10 + i64::from(b - b'0'));
    Some((Some(value * 10i64.pow(9 - count as u32)), start + count))
}

fn read_offset(
    text: &[u8],
    minutes: Minutes,
    seconds: bool,
    colon: bool,
    zero: &str,
) -> Option<(i32, usize)> {
    if text.starts_with(zero.as_bytes()) {
        return Some((0, zero.len()));
    }
    let negative = match text.first()? {
        b'+' => false,
        b'-' => true,
        _ => return None,
    };
    // Two more digits, after a colon if there has to be one.
    let more = |at: usize| {
        let digits = if colon { at + 1 } else { at };
        let found = !colon || text.get(at) == Some(&b':');
        two_digits(text, digits).filter(|&n| found && n < 60).map(|n| (n, digits + 2))
    };
    let hours = two_digits(text, 1)?;
    let (m, at) = match (more(3), minutes) {
        (Some(found), _) => found,
        (None, Minutes::IfAny) => (0, 3),
        (None, Minutes::Always) => return None,
    };
    let (s, at) = if seconds { more(at).unwrap_or((0, at)) } else { (0, at) };
    Some((offset(negative, hours, m, s)?, at))
}

/// `GMT`, `GMT+1`, `GMT+01:30`.
fn local_offset(text: &[u8], full: bool) -> Option<(i32, usize)> {
    let rest = text.strip_prefix(b"GMT")?;
    let negative = match rest.first() {
        Some(b'+') => false,
        Some(b'-') => true,
        _ => return Some((0, 3)),
    };
    let (hours, mut at) = if full {
        (two_digits(rest, 1)?, 3)
    } else {
        let count = digits(&rest[1..], 2);
        let value = rest[1..1 + count].iter().fold(0, |n, b| n * 10 + i32::from(b - b'0'));
        (value, 1 + (count > 0).then_some(count)?)
    };
    if full && rest.get(at) != Some(&b':') {
        return None;
    }
    let mut parts = [0, 0];
    for part in &mut parts {
        if rest.get(at) != Some(&b':') {
            break;
        }
        *part = two_digits(rest, at + 1)?;
        at += 3;
    }
    Some((offset(negative, hours, parts[0], parts[1])?, 3 + at))
}

/// `Z`, `+01:00`, `UTC`, `GMT-03:30`, `Europe/Berlin`.
pub(crate) fn zone_id(text: &[u8]) -> Option<(TimeZone, usize)> {
    let offset_at = |at: usize| read_offset(&text[at..], Minutes::Always, true, true, "!");
    match text {
        [b'+' | b'-', ..] => offset_at(0).map(|(offset, end)| (TimeZone::fixed("", offset), end)),
        [b'G', b'M', b'T', b'0', ..] => TimeZone::region_prefix(&text[..4]),
        [b'U', b'T', b'C', ..] | [b'G', b'M', b'T', ..] | [b'U', b'T', ..] => {
            let prefix = match text {
                [b'U', b'T', b'C', ..] => "UTC",
                [b'G', ..] => "GMT",
                _ => "UT",
            };
            let (offset, end) = offset_at(prefix.len()).unwrap_or((0, 0));
            let zone = match offset {
                0 => TimeZone::parse(prefix).ok()?,
                offset => TimeZone::fixed(prefix, offset),
            };
            Some((zone, prefix.len() + end))
        }
        _ => TimeZone::region_prefix(text)
            .or_else(|| (text.first() == Some(&b'Z')).then_some((TimeZone::UTC, 1))),
    }
}
