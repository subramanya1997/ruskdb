//! Writing a moment along the items of a pattern.

use std::fmt::Write;

use crate::Locale;
use crate::civil::{DAY, WeekRule};
use crate::names;
use crate::pattern::{Field, Item, Minutes, Sign};
use crate::resolve::date_field;
use crate::zone::TimeZone;
use crate::zone_names;

/// A moment as its time zone has it.
pub(crate) struct Shown<'a> {
    pub days: i64,
    pub second: i64,
    pub nano: i64,
    pub offset: i32,
    pub zone: &'a TimeZone,
    /// Since the epoch.
    pub seconds: i64,
    pub weeks: WeekRule,
    pub locale: Locale,
}

/// `None` if a value is too long for its place in the pattern.
pub(crate) fn print(items: &[Item], shown: &Shown<'_>, out: &mut String) -> Option<()> {
    items.iter().try_for_each(|item| shown.item(item, out))
}

impl Shown<'_> {
    fn field(&self, field: Field) -> i64 {
        let hour = self.second / 3600;
        match field {
            Field::HalfDay => hour / 12,
            Field::HalfDayHour => hour % 12,
            Field::HalfDayClockHour => (hour + 11) % 12 + 1,
            Field::Hour => hour,
            Field::ClockHour => (hour + 23) % 24 + 1,
            Field::Minute => self.second / 60 % 60,
            Field::Second => self.second % 60,
            Field::Nano => self.nano,
            Field::MilliOfDay => self.second * 1000 + self.nano / 1_000_000,
            Field::NanoOfDay => self.second * 1_000_000_000 + self.nano,
            Field::Offset => self.offset.into(),
            _ => date_field(self.days, field, self.weeks).unwrap_or(0),
        }
    }

    fn item(&self, item: &Item, out: &mut String) -> Option<()> {
        match item {
            Item::Literal(literal) => out.push_str(literal),
            &Item::Number { field, min, max, sign, .. } => number(self.field(field), min, max, sign, out)?,
            &Item::ShortYear { field, .. } => {
                let _ = write!(out, "{:02}", self.field(field).unsigned_abs() % 100);
            }
            &Item::Fraction { min, max, point } => fraction(self.nano, min, max, point, out),
            &Item::Text { field, width } => match names::name(field, self.field(field), width, self.locale) {
                Some(name) => out.push_str(name),
                None => number(self.field(field), 1, 19, Sign::Minus, out)?,
            },
            &Item::DayPeriod(width) => out.push_str(names::day_period(self.second / 60, width, self.locale)),
            &Item::Offset { minutes, seconds, colon, zero } => {
                offset(self.offset, minutes, seconds, colon, zero, out);
            }
            &Item::LocalOffset { full } => local_offset(self.offset, full, out),
            Item::ZoneId => {
                let _ = write!(out, "{}", self.zone);
            }
            &Item::ZoneName { full, generic } => {
                out.push_str(&zone_names::name(self.zone, self.seconds, full, generic, self.locale));
            }
            Item::Optional(items) => print(items, self, out)?,
            Item::Either(items) => self.item(&items[0], out)?,
            Item::Padded { width, item } => {
                let start = out.len();
                self.item(item, out)?;
                let missing = width.checked_sub(out[start..].chars().count())?;
                out.insert_str(start, &" ".repeat(missing));
            }
        }
        Some(())
    }
}

/// The days and the second of the day of a time `offset` seconds
/// ahead of UTC.
pub(crate) fn local(seconds: i64, offset: i32) -> (i64, i64) {
    let local = seconds + i64::from(offset);
    (local.div_euclid(DAY), local.rem_euclid(DAY))
}

fn number(value: i64, min: usize, max: usize, sign: Sign, out: &mut String) -> Option<()> {
    let digits = value.unsigned_abs().to_string();
    if digits.len() > max {
        return None;
    }
    match sign {
        Sign::Never if value < 0 => return None,
        _ if value < 0 => out.push('-'),
        Sign::PlusIfLong if digits.len() > min => out.push('+'),
        _ => {}
    }
    out.extend(std::iter::repeat_n('0', min.saturating_sub(digits.len())));
    out.push_str(&digits);
    Some(())
}

/// Zeros at the end are left out as far as `min` allows.
fn fraction(nano: i64, min: usize, max: usize, point: Option<char>, out: &mut String) {
    let digits = format!("{nano:09}");
    let used = digits[..max].trim_end_matches('0').len().max(min);
    if used > 0 {
        out.extend(point);
        out.push_str(&digits[..used]);
    }
}

fn offset(offset: i32, minutes: Minutes, seconds: bool, colon: bool, zero: &str, out: &mut String) {
    let total = offset.unsigned_abs();
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    // Seconds that do not show do not count.
    if h == 0 && m == 0 && (!seconds || s == 0) {
        return out.push_str(zero);
    }
    let colon = if colon { ":" } else { "" };
    let _ = write!(out, "{}{h:02}", if offset < 0 { '-' } else { '+' });
    if minutes == Minutes::Always || m > 0 {
        let _ = write!(out, "{colon}{m:02}");
    }
    if seconds && s > 0 {
        let _ = write!(out, "{colon}{s:02}");
    }
}

fn local_offset(offset: i32, full: bool, out: &mut String) {
    out.push_str("GMT");
    if offset == 0 {
        return;
    }
    let total = offset.unsigned_abs();
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    out.push(if offset < 0 { '-' } else { '+' });
    let _ = if full { write!(out, "{h:02}:{m:02}") } else { write!(out, "{h}") };
    if !full && (m > 0 || s > 0) {
        let _ = write!(out, ":{m:02}");
    }
    if s > 0 {
        let _ = write!(out, ":{s:02}");
    }
}
