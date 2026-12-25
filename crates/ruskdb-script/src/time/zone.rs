//! Time zones: fixed offsets, and regions from the bundled tz database.

use std::sync::LazyLock;

use jiff::tz::{AmbiguousOffset, TimeZone, TimeZoneDatabase};

use crate::error::{Result, date_time, throw};
use crate::time::calendar::{DateTime, Instant};
use crate::types;

static ZONES: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);

/// The names of all regions.
pub(crate) fn all() -> impl Iterator<Item = String> {
    ZONES.available().map(|name| name.as_str().to_string())
}

#[derive(Debug, Clone)]
pub(crate) enum Zone {
    /// Seconds east of Greenwich.
    Offset(i32),
    Region(TimeZone, Box<str>),
}

impl PartialEq for Zone {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Zone::Offset(a), Zone::Offset(b)) => a == b,
            (Zone::Region(_, a), Zone::Region(_, b)) => a == b,
            _ => false,
        }
    }
}

/// `Z`, `+02:00` or `-01:30:15`.
pub(crate) fn show_offset(offset: i32) -> String {
    if offset == 0 {
        return "Z".to_string();
    }
    let size = offset.unsigned_abs();
    let sign = if offset < 0 { '-' } else { '+' };
    let mut text = format!("{sign}{:02}:{:02}", size / 3600, size / 60 % 60);
    if !size.is_multiple_of(60) {
        text.push_str(&format!(":{:02}", size % 60));
    }
    text
}

pub(crate) fn check_offset(seconds: i64) -> Result<i32> {
    if seconds.abs() > 18 * 3600 {
        return Err(date_time("Zone offset not in valid range: -18:00 to +18:00"));
    }
    Ok(seconds as i32)
}

/// `Z`, `+h`, `+hh`, `+hh:mm`, `+hhmm`, `+hh:mm:ss` or `+hhmmss`.
pub(crate) fn read_offset(text: &str) -> Result<i32> {
    if matches!(text, "Z" | "z") {
        return Ok(0);
    }
    let invalid = || date_time(format!("Invalid ID for ZoneOffset, invalid format: {text}"));
    let (sign, digits) = match text.as_bytes() {
        [b'+', ..] => (1, &text[1..]),
        [b'-', ..] => (-1, &text[1..]),
        _ => return Err(invalid()),
    };
    let parts: Vec<&str> = match (digits.contains(':'), digits.len()) {
        (true, 5 | 8) => digits.split(':').collect(),
        (false, 1 | 2) => vec![digits],
        (false, 4) if digits.is_ascii() => vec![&digits[..2], &digits[2..]],
        (false, 6) if digits.is_ascii() => vec![&digits[..2], &digits[2..4], &digits[4..]],
        _ => return Err(invalid()),
    };
    let mut seconds = 0;
    for (part, unit) in parts.iter().zip([3600, 60, 1]) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let value: i64 = part.parse().map_err(|_| invalid())?;
        if unit < 3600 && value > 59 {
            return Err(date_time(format!(
                "Zone offset minutes not in valid range: value {value} is not in the range 0 to 59"
            )));
        }
        seconds += value * unit;
    }
    check_offset(sign * seconds)
}

impl Zone {
    pub const UTC: Zone = Zone::Offset(0);

    pub fn named(id: &str) -> Result<Zone> {
        if id == "Z" || id.starts_with(['+', '-']) {
            return read_offset(id).map(Zone::Offset);
        }
        for prefix in ["UTC", "GMT", "UT"] {
            if let Some(rest) = id.strip_prefix(prefix)
                && rest.starts_with(['+', '-'])
            {
                let offset = read_offset(rest)?;
                let zone = jiff::tz::Offset::from_seconds(offset).map(TimeZone::fixed);
                let shown =
                    if offset == 0 { prefix.to_string() } else { format!("{prefix}{}", show_offset(offset)) };
                return zone.map(|z| Zone::Region(z, shown.into())).map_err(|e| date_time(e.to_string()));
            }
        }
        let known = id.len() >= 2 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._~+-".contains(&b));
        if !known {
            return Err(date_time(format!("Invalid ID for region-based ZoneId, invalid format: {id}")));
        }
        // Lookups ignore case, Java does not.
        match ZONES.get(id) {
            Ok(zone) if zone.iana_name().is_none_or(|name| name == id) => Ok(Zone::Region(zone, id.into())),
            _ => Err(throw(types::ZONE_RULES, format!("Unknown time-zone ID: {id}"))),
        }
    }

    pub fn id(&self) -> String {
        match self {
            Zone::Offset(offset) => show_offset(*offset),
            Zone::Region(_, id) => id.to_string(),
        }
    }

    pub fn offset_at(&self, at: Instant) -> i32 {
        match self {
            Zone::Offset(offset) => *offset,
            Zone::Region(zone, _) => zone.to_offset(timestamp(at)).seconds(),
        }
    }

    /// The offset and whether daylight saving time is in force.
    pub fn is_daylight_at(&self, at: Instant) -> bool {
        match self {
            Zone::Offset(_) => false,
            Zone::Region(zone, _) => zone.to_offset_info(timestamp(at)).dst().is_dst(),
        }
    }

    pub fn is_fixed(&self) -> bool {
        match self {
            Zone::Offset(_) => true,
            Zone::Region(zone, _) => zone.to_fixed_offset().is_ok(),
        }
    }

    /// Without what daylight saving time adds.
    pub fn standard_offset_at(&self, at: Instant) -> i32 {
        let Zone::Region(zone, _) = self else { return self.offset_at(at) };
        if !self.is_daylight_at(at) {
            return self.offset_at(at);
        }
        let earlier = zone.preceding(timestamp(at)).find(|change| !change.dst().is_dst());
        earlier.map_or_else(|| self.offset_at(at), |change| change.offset().seconds())
    }

    /// Whether clocks will be changed for daylight saving time.
    pub fn changes_after(&self, at: Instant) -> bool {
        match self {
            Zone::Offset(_) => false,
            Zone::Region(zone, _) => {
                zone.following(timestamp(at)).take(2).any(|change| change.dst().is_dst())
            }
        }
    }

    /// A region that never changes its clocks is as good as its offset.
    pub fn normalized(&self) -> Zone {
        match self {
            Zone::Region(zone, _) => match zone.to_fixed_offset() {
                Ok(offset) => Zone::Offset(offset.seconds()),
                Err(_) => self.clone(),
            },
            offset => offset.clone(),
        }
    }

    pub fn abbreviation_at(&self, at: Instant) -> String {
        match self {
            Zone::Offset(offset) => show_offset(*offset),
            Zone::Region(zone, _) => zone.to_offset_info(timestamp(at)).abbreviation().to_string(),
        }
    }

    /// Finds the offset for a local time. One that a clock change skips is
    /// moved on by the length of the gap; of two offsets, the preferred one
    /// is taken, or else the earlier.
    pub fn resolve(&self, local: DateTime, preferred: Option<i32>) -> Result<(DateTime, i32)> {
        let zone = match self {
            Zone::Offset(offset) => return Ok((local, *offset)),
            Zone::Region(zone, _) => zone,
        };
        let Some(civil) = civil(local) else {
            let at = Instant { seconds: local.seconds(), nanos: 0 };
            return Ok((local, self.offset_at(at)));
        };
        Ok(match zone.to_ambiguous_timestamp(civil).offset() {
            AmbiguousOffset::Unambiguous { offset } => (local, offset.seconds()),
            AmbiguousOffset::Gap { before, after } => {
                let gap = (after.seconds() - before.seconds()) as i128;
                (local.plus_nanos(gap * 1_000_000_000)?, after.seconds())
            }
            AmbiguousOffset::Fold { before, after } => match preferred {
                Some(wanted) if wanted == after.seconds() => (local, wanted),
                _ => (local, before.seconds()),
            },
        })
    }

    /// The other offset of a local time that happens twice.
    pub fn at_overlap(&self, local: DateTime, later: bool) -> Option<i32> {
        let Zone::Region(zone, _) = self else { return None };
        match zone.to_ambiguous_timestamp(civil(local)?).offset() {
            AmbiguousOffset::Fold { before, after } => Some(if later { after } else { before }.seconds()),
            _ => None,
        }
    }
}

/// The database covers years -9999 to 9999; before and after, the first and
/// last rules hold.
fn timestamp(at: Instant) -> jiff::Timestamp {
    let limits = (jiff::Timestamp::MIN.as_second(), jiff::Timestamp::MAX.as_second());
    jiff::Timestamp::from_second(at.seconds.clamp(limits.0, limits.1)).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

fn civil(local: DateTime) -> Option<jiff::civil::DateTime> {
    let (date, time) = (local.date, local.time);
    jiff::civil::DateTime::new(
        i16::try_from(date.year).ok().filter(|y| y.abs() < 9999)?,
        date.month as i8,
        date.day as i8,
        time.hour() as i8,
        time.minute() as i8,
        time.second() as i8,
        time.nano() as i32,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::calendar::{Date, Time};

    fn local(day: i64, hour: i64) -> DateTime {
        DateTime { date: Date::new(2024, 3, day).unwrap(), time: Time::new(hour, 30, 0, 0).unwrap() }
    }

    #[test]
    fn offsets_have_many_spellings() {
        for text in ["+02:00", "+0200", "+02", "+2", "+02:00:00", "+020000"] {
            assert_eq!(read_offset(text).unwrap(), 7200, "{text}");
        }
        assert_eq!(show_offset(-5400), "-01:30");
        assert!(read_offset("+19").is_err());
        assert!(read_offset("+é").is_err());
    }

    #[test]
    fn a_skipped_hour_moves_on() {
        let zone = Zone::named("Europe/Paris").unwrap();
        let (moved, offset) = zone.resolve(local(31, 2), None).unwrap();
        assert_eq!((moved.time.hour(), offset), (3, 7200));
        assert!(Zone::named("Mars/Olympus").is_err());
        assert!(Zone::named("europe/paris").is_err());
    }
}
