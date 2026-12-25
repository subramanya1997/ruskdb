//! Time zones: the IDs Elasticsearch accepts, and the offsets they stand
//! for at any time.
//!
//! The rules come from jiff's copy of the IANA database, which is compiled
//! in, as the server's container has none.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, LazyLock, RwLock};

use jiff::Timestamp;
use jiff::tz::TimeZoneDatabase;

use crate::DateError;
use crate::civil::{DAY, ERA_DAYS};

/// No offset is further from UTC than this.
const MAX_OFFSET: i32 = 18 * 3600;

/// 2100-01-01 and 2500-01-01. Changes up to the first are kept in a table;
/// after it the same rules apply every year, and the calendar repeats every
/// 400 years.
const TABLE_END: i64 = 4_102_444_800;
const REPEAT_END: i64 = TABLE_END + ERA_DAYS * DAY;

static DATABASE: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);

/// Every zone used so far. There are some 600 IDs, so it stays small.
static REGIONS: LazyLock<RwLock<HashMap<&'static str, Arc<Region>>>> = LazyLock::new(RwLock::default);

/// The IDs of the database that Elasticsearch knows too.
static IDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    // Known to IANA, but not to Java.
    const LEFT_OUT: [&str; 7] = ["EST", "MST", "HST", "ROC", "Factory", "GMT+0", "GMT-0"];
    let names = DATABASE.available().map(|n| n.as_str().to_owned());
    names.filter(|n| !LEFT_OUT.contains(&n.as_str())).map(|n| &*Box::leak(n.into_boxed_str())).collect()
});

pub(crate) struct Region {
    pub id: &'static str,
    /// When each offset starts to apply, in seconds. The first one applies
    /// to all earlier times too.
    starts: Vec<i64>,
    offsets: Vec<i32>,
    /// What the database calls its latest time without daylight saving, and
    /// the offset of that.
    pub abbreviation: String,
    pub standard_offset: i32,
    rules: jiff::tz::TimeZone,
}

/// A time zone: a fixed offset from UTC, or a region with its rules.
#[derive(Clone)]
pub struct TimeZone(Kind);

#[derive(Clone)]
enum Kind {
    /// With the letters its ID starts with (`UTC`, `GMT` or `UT`), if any.
    Fixed {
        prefix: &'static str,
        offset: i32,
    },
    Region(Arc<Region>),
}

/// A time for which one offset applies, and how it began.
pub(crate) struct Period {
    pub offset: i32,
    pub change: Option<Change>,
}

pub(crate) struct Change {
    /// Seconds since the epoch.
    pub at: i64,
    pub offset_before: i32,
}

impl TimeZone {
    pub const UTC: TimeZone = TimeZone::fixed("", 0);

    pub(crate) const fn fixed(prefix: &'static str, offset: i32) -> TimeZone {
        TimeZone(Kind::Fixed { prefix, offset })
    }

    /// A zone by its ID: `Europe/Berlin`, `UTC`, `Z`, `+01:00`, `-5`,
    /// `GMT+0130`. Upper and lower case matter.
    pub fn parse(id: &str) -> Result<TimeZone, DateError> {
        if id == "Z" {
            return Ok(TimeZone::UTC);
        }
        // One letter is no region.
        if id.starts_with(['+', '-']) || id.chars().nth(1).is_none() {
            return parse_offset_id(id).map(|offset| TimeZone::fixed("", offset));
        }
        for prefix in ["UTC", "GMT", "UT"] {
            match id.strip_prefix(prefix) {
                Some("") if prefix == "UT" => return Ok(TimeZone::fixed(prefix, 0)),
                Some(rest) if rest.starts_with(['+', '-']) => {
                    let offset = parse_offset_id(rest)
                        .map_err(|_| DateError::new(format!("Invalid ID for offset-based ZoneId: {id}")))?;
                    // Without an offset it is the region of that name.
                    return match offset {
                        0 => TimeZone::parse(prefix),
                        _ => Ok(TimeZone::fixed(prefix, offset)),
                    };
                }
                _ => {}
            }
        }
        match region(id) {
            Some(region) => Ok(TimeZone(Kind::Region(region))),
            None if is_region_id(id) => Err(DateError::new(format!("Unknown time-zone ID: {id}"))),
            None => Err(DateError::new(format!("Invalid ID for region-based ZoneId, invalid format: {id}"))),
        }
    }

    /// The longest zone ID that `text` starts with, and its length.
    pub(crate) fn region_prefix(text: &[u8]) -> Option<(TimeZone, usize)> {
        let is_id = |b: &u8| b.is_ascii_alphanumeric() || b"/_+-".contains(b);
        let longest = text.iter().take(40).take_while(|b| is_id(b)).count();
        let id = std::str::from_utf8(&text[..longest]).ok()?;
        (1..=longest).rev().find_map(|n| Some((TimeZone(Kind::Region(region(&id[..n])?)), n)))
    }

    /// Whether the offset is always the same.
    pub(crate) fn is_fixed(&self) -> bool {
        self.region().is_none_or(|region| region.starts.len() == 1)
    }

    /// Seconds to add to UTC at `seconds` since the epoch.
    pub(crate) fn offset_at(&self, seconds: i64) -> i32 {
        match &self.0 {
            Kind::Fixed { offset, .. } => *offset,
            Kind::Region(region) => region.offset_at(seconds),
        }
    }

    /// The time around `seconds` for which one offset applies.
    #[inline]
    pub(crate) fn period_at(&self, seconds: i64) -> Period {
        match &self.0 {
            Kind::Fixed { offset, .. } => Period { offset: *offset, change: None },
            Kind::Region(region) => region.period_at(seconds),
        }
    }

    /// Seconds since the epoch at a local time. Of a time that occurs
    /// twice the earlier one is meant, or the one with `preferred` as its
    /// offset. A time that was skipped is moved on by what was skipped.
    pub(crate) fn seconds_at(&self, local: i64, preferred: Option<i32>) -> i64 {
        let Kind::Region(region) = &self.0 else {
            return local - i64::from(self.offset_at(local));
        };
        let before = region.offset_at(local - DAY);
        let after = region.offset_at(local + DAY);
        let at = |offset: i32| local - i64::from(offset);
        if before == after && region.offset_at(at(before)) == before {
            return at(before);
        }
        let holds = |offset: i32| region.offset_at(at(offset)) == offset;
        if let Some(offset) = preferred
            && holds(offset)
        {
            return at(offset);
        }
        at(if !holds(before) && holds(after) { after } else { before })
    }

    /// The region, unless the zone is only an offset.
    pub(crate) fn region(&self) -> Option<&Region> {
        match &self.0 {
            Kind::Fixed { .. } => None,
            Kind::Region(region) => Some(region),
        }
    }
}

/// Zones are the same if they have the same ID.
impl PartialEq for TimeZone {
    fn eq(&self, other: &TimeZone) -> bool {
        match (&self.0, &other.0) {
            (Kind::Region(a), Kind::Region(b)) => a.id == b.id,
            (Kind::Fixed { prefix: a, offset: x }, Kind::Fixed { prefix: b, offset: y }) => (a, x) == (b, y),
            _ => false,
        }
    }
}

impl Eq for TimeZone {}

impl fmt::Display for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Kind::Region(region) => f.write_str(region.id),
            Kind::Fixed { prefix, offset: 0 } => f.write_str(if prefix.is_empty() { "Z" } else { prefix }),
            Kind::Fixed { prefix, offset } => {
                f.write_str(prefix)?;
                let (sign, rest) = (if *offset < 0 { '-' } else { '+' }, offset.unsigned_abs());
                write!(f, "{sign}{:02}:{:02}", rest / 3600, rest / 60 % 60)?;
                if rest % 60 != 0 { write!(f, ":{:02}", rest % 60) } else { Ok(()) }
            }
        }
    }
}

impl fmt::Debug for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TimeZone({self})")
    }
}

impl Region {
    fn load(id: &'static str) -> Option<Region> {
        let rules = DATABASE.get(id).ok()?;
        let first = rules.to_offset_info(Timestamp::MIN);
        let mut region = Region {
            id,
            starts: vec![i64::MIN],
            offsets: vec![first.offset().seconds()],
            abbreviation: first.abbreviation().to_owned(),
            standard_offset: first.offset().seconds(),
            rules: rules.clone(),
        };
        for change in rules.following(Timestamp::MIN) {
            let (at, offset) = (change.timestamp().as_second(), change.offset().seconds());
            if at >= TABLE_END {
                break;
            }
            if !change.dst().is_dst() {
                region.abbreviation = change.abbreviation().to_owned();
                region.standard_offset = offset;
            }
            // A change of name only is no change here.
            if region.offsets.last() != Some(&offset) {
                region.starts.push(at);
                region.offsets.push(offset);
            }
        }
        Some(region)
    }

    /// The abbreviation and offset at a moment, and whether they are those of
    /// daylight saving time.
    pub fn abbreviation_at(&self, seconds: i64) -> (String, i32, bool) {
        let info = self.rules.to_offset_info(timestamp(seconds));
        (info.abbreviation().to_owned(), info.offset().seconds(), info.dst().is_dst())
    }

    pub fn offset_at(&self, seconds: i64) -> i32 {
        if seconds >= TABLE_END {
            return self.rules.to_offset(timestamp(seconds)).seconds();
        }
        let after = self.starts.partition_point(|&start| start <= seconds);
        self.offsets[after.saturating_sub(1)]
    }

    #[inline]
    fn period_at(&self, seconds: i64) -> Period {
        if seconds >= TABLE_END {
            return self.late_period_at(seconds);
        }
        let last = self.starts.partition_point(|&start| start <= seconds).saturating_sub(1);
        let change = last
            .checked_sub(1)
            .map(|before| Change { at: self.starts[last], offset_before: self.offsets[before] });
        Period { offset: self.offsets[last], change }
    }

    #[cold]
    fn late_period_at(&self, seconds: i64) -> Period {
        let known = timestamp(seconds).as_second();
        let offset_at = |at: i64| self.rules.to_offset(timestamp(at)).seconds();
        let offset = offset_at(known);
        // One more second, as a change at the very moment counts too.
        let after = Timestamp::from_second(known + 1).unwrap_or(Timestamp::MAX);
        let change = self.rules.preceding(after).find_map(|change| {
            let at = change.timestamp().as_second();
            let offset_before = offset_at(at - 1);
            (offset_before != offset).then_some(Change { at: at + (seconds - known), offset_before })
        });
        Period { offset, change }
    }
}

/// `seconds` as jiff sees it, or a time with the same offset if that is
/// out of its range.
fn timestamp(seconds: i64) -> Timestamp {
    let seconds = if seconds >= REPEAT_END {
        TABLE_END + (seconds - TABLE_END) % (REPEAT_END - TABLE_END)
    } else {
        seconds
    };
    Timestamp::from_second(seconds).unwrap_or(Timestamp::MIN)
}

fn region(id: &str) -> Option<Arc<Region>> {
    let id = *IDS.get(id)?;
    if let Some(region) = REGIONS.read().ok()?.get(id) {
        return Some(region.clone());
    }
    let region = Arc::new(Region::load(id)?);
    REGIONS.write().ok()?.insert(id, region.clone());
    Some(region)
}

fn is_region_id(id: &str) -> bool {
    id.len() >= 2
        && id.starts_with(|c: char| c.is_ascii_alphabetic())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"~/._+-".contains(&b))
}

/// `+h`, `+hh`, `+hh:mm`, `+hhmm`, `+hh:mm:ss` or `+hhmmss`.
fn parse_offset_id(id: &str) -> Result<i32, DateError> {
    let mut chars = id.chars();
    if let (Some(sign), Some(digit), None) = (chars.next(), chars.next(), chars.next()) {
        return parse_offset_id(&format!("{sign}0{digit}"));
    }
    let invalid = |reason: &str| DateError::new(format!("Invalid ID for ZoneOffset, {reason}: {id}"));
    // More than any of these has are not needed to see that it is none.
    let chars: Vec<char> = id.chars().take(10).collect();
    let (count, colon) = match chars.len() {
        3 => (1, false),
        5 => (2, false),
        6 => (2, true),
        7 => (3, false),
        9 => (3, true),
        _ => return Err(invalid("invalid format")),
    };
    let mut parts = [0; 3];
    let mut rest = &chars[1..];
    for (i, part) in parts.iter_mut().enumerate().take(count) {
        if colon && i > 0 {
            rest = rest.strip_prefix(&[':']).ok_or_else(|| invalid("colon not found when expected"))?;
        }
        let digits;
        (digits, rest) = rest.split_at(rest.len().min(2));
        let number = digits.iter().try_fold(0, |n, c| Some(n * 10 + c.to_digit(10)? as i32));
        *part = number.ok_or_else(|| invalid("non numeric characters found"))?;
    }
    let negative = chars[0] == '-';
    for (part, (name, max)) in parts.into_iter().zip([("hours", 18), ("minutes", 59), ("seconds", 59)]) {
        if part > max {
            let value = if negative { -part } else { part };
            let range = format!("value {value} is not in the range -{max} to {max}");
            return Err(DateError::new(format!("Zone offset {name} not in valid range: {range}")));
        }
    }
    offset(negative, parts[0], parts[1], parts[2])
        .ok_or_else(|| DateError::new("Zone offset not in valid range: -18:00 to +18:00"))
}

pub(crate) fn offset(negative: bool, hours: i32, minutes: i32, seconds: i32) -> Option<i32> {
    let total = hours * 3600 + minutes * 60 + seconds;
    let fits = minutes < 60 && seconds < 60 && total <= MAX_OFFSET;
    fits.then_some(if negative { -total } else { total })
}

pub(crate) fn two_digits(text: &[u8], at: usize) -> Option<i32> {
    let (a, b) = (text.get(at)?.wrapping_sub(b'0'), text.get(at + 1)?.wrapping_sub(b'0'));
    (a < 10 && b < 10).then_some(i32::from(a) * 10 + i32::from(b))
}
