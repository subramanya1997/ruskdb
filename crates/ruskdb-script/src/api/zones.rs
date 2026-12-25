//! Time zones, weeks that begin on other days, and `DateTimeFormatter`.

use super::Builder;
use super::misc::Locale;
use super::spans;
use super::string::chars;
use super::time::{TextStyle, install_styles, instant, own};
use crate::error::{Result, date_time, illegal_argument, null_pointer};
use crate::map::{Map, MapKind};
use crate::ops::wrong_class;
use crate::text::Out;
use crate::time::format::{Formatter, formatter};
use crate::time::names::{self, Style};
use crate::time::zone::{self, Zone, check_offset, read_offset};
use crate::time::{Field, Temporal, Unit};
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Value};

pub(super) fn install(b: &mut Builder) {
    install_ids(b);
    install_offsets(b);
    install_rules(b);
    install_weeks(b);
    install_formatters(b);
    install_styles(b);
}

pub(super) fn zone_of(value: &Value) -> Result<&Zone> {
    match value.as_obj::<Zone>() {
        Some(zone) => Ok(zone),
        None if value.is_null() => Err(null_pointer("zone")),
        None => Err(wrong_class(value, ty::class(types::ZONE_ID))),
    }
}

/// Seconds east of Greenwich.
pub(super) fn zone_offset(value: &Value) -> Result<i32> {
    match zone_of(value)? {
        Zone::Offset(offset) => Ok(*offset),
        _ => Err(wrong_class(value, ty::class(types::ZONE_OFFSET))),
    }
}

impl Object for Zone {
    fn class(&self) -> ClassId {
        match self {
            Zone::Offset(_) => types::ZONE_OFFSET,
            Zone::Region(..) => types::ZONE_ID,
        }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.id())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Zone>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        match self {
            Zone::Offset(offset) => *offset,
            Zone::Region(_, id) => Value::str(&**id).hash_code(),
        }
    }

    fn compare(&self, other: &Value) -> Option<std::cmp::Ordering> {
        match (self, other.as_obj::<Zone>()?) {
            // The one furthest east comes first.
            (Zone::Offset(a), Zone::Offset(b)) => Some(b.cmp(a)),
            _ => None,
        }
    }
}

/// `ZoneId.SHORT_IDS`.
const SHORT_IDS: [(&str, &str); 28] = [
    ("ACT", "Australia/Darwin"),
    ("AET", "Australia/Sydney"),
    ("AGT", "America/Argentina/Buenos_Aires"),
    ("ART", "Africa/Cairo"),
    ("AST", "America/Anchorage"),
    ("BET", "America/Sao_Paulo"),
    ("BST", "Asia/Dhaka"),
    ("CAT", "Africa/Harare"),
    ("CNT", "America/St_Johns"),
    ("CST", "America/Chicago"),
    ("CTT", "Asia/Shanghai"),
    ("EAT", "Africa/Addis_Ababa"),
    ("ECT", "Europe/Paris"),
    ("IET", "America/Indiana/Indianapolis"),
    ("IST", "Asia/Kolkata"),
    ("JST", "Asia/Tokyo"),
    ("MIT", "Pacific/Apia"),
    ("NET", "Asia/Yerevan"),
    ("NST", "Pacific/Auckland"),
    ("PLT", "Asia/Karachi"),
    ("PNT", "America/Phoenix"),
    ("PRT", "America/Puerto_Rico"),
    ("PST", "America/Los_Angeles"),
    ("SST", "Pacific/Guadalcanal"),
    ("VST", "Asia/Ho_Chi_Minh"),
    ("EST", "America/Panama"),
    ("MST", "America/Phoenix"),
    ("HST", "Pacific/Honolulu"),
];

/// The name of a region that has a short one.
pub(super) fn long_id(id: &str) -> &str {
    SHORT_IDS.iter().find(|(short, _)| *short == id).map_or(id, |(_, long)| long)
}

fn text_map(entries: impl Iterator<Item = (&'static str, &'static str)>) -> Value {
    let map = Map::new(MapKind::Immutable);
    entries.for_each(|(key, value)| {
        map.put(Value::str(key), Value::str(value));
    });
    Value::Map(map)
}

fn install_ids(b: &mut Builder) {
    b.class(types::ZONE_ID)
        .constant("Map SHORT_IDS", || text_map(SHORT_IDS.into_iter()))
        .fixed("Set getAvailableZoneIds()", |_, _| {
            let set = Map::new_set(MapKind::Hash);
            zone::all().for_each(|id| {
                set.put(Value::str(id), Value::Null);
            });
            Ok(Value::Map(set))
        })
        .fixed("ZoneId from(TemporalAccessor)", |_, a| {
            let at = own(&a[0])?;
            at.zone().map(Value::obj).ok_or_else(|| at.unobtainable(types::ZONE_ID))
        })
        .fixed("ZoneId of(String)", |_, a| Zone::named(a[0].as_str()?).map(Value::obj))
        .fixed("ZoneId of(String, Map)", |vm, a| {
            let long = super::map::get(vm, &a[1], &a[0])?;
            Zone::named(if long.is_null() { &a[0] } else { &long }.as_str()?).map(Value::obj)
        })
        .fixed("ZoneId ofOffset(String, ZoneOffset)", |_, a| {
            let (prefix, offset) = (a[0].as_str()?, zone_of(&a[1])?);
            match prefix {
                "" => Ok(a[1].clone()),
                "GMT" | "UTC" | "UT" if *offset == Zone::UTC => Zone::named(prefix).map(Value::obj),
                "GMT" | "UTC" | "UT" => Zone::named(&format!("{prefix}{}", offset.id())).map(Value::obj),
                _ => Err(illegal_argument(format!("prefix should be GMT, UTC or UT, is: {prefix}"))),
            }
        })
        .fixed("ZoneId systemDefault()", |_, _| Zone::named("GMT").map(Value::obj))
        .method("String getDisplayName(TextStyle, Locale)", |_, a| {
            let id = zone_of(&a[0])?.id();
            let full = a[1].as_obj::<TextStyle>().is_some_and(|style| style.style() == Style::Full);
            let name = if full { names::zone(&id, None).map(str::to_string) } else { None };
            Ok(Value::str(name.unwrap_or(id)))
        })
        .method("String getId()", |_, a| Ok(Value::str(zone_of(&a[0])?.id())))
        .method("ZoneRules getRules()", |_, a| Ok(Value::obj(Rules(zone_of(&a[0])?.clone()))))
        .method("ZoneId normalized()", |_, a| Ok(Value::obj(zone_of(&a[0])?.normalized())));
}

fn install_offsets(b: &mut Builder) {
    /// Hours, minutes and seconds, which have to point the same way.
    fn made(a: &[Value]) -> Result {
        let part = |at: usize| a.get(at).map_or(0, Value::to_i64);
        let (hours, minutes, seconds) = (part(0), part(1), part(2));
        if hours.abs() > 18 {
            return Err(date_time(format!(
                "Zone offset hours not in valid range: value {hours} is not in the range -18 to 18"
            )));
        }
        if hours > 0 && (minutes < 0 || seconds < 0) {
            return Err(date_time(
                "Zone offset minutes and seconds must be positive because hours is positive",
            ));
        }
        if hours < 0 && (minutes > 0 || seconds > 0) {
            return Err(date_time(
                "Zone offset minutes and seconds must be negative because hours is negative",
            ));
        }
        if (minutes > 0 && seconds < 0) || (minutes < 0 && seconds > 0) {
            return Err(date_time("Zone offset minutes and seconds must have the same sign"));
        }
        for (name, value) in [("minutes", minutes), ("seconds", seconds)] {
            if value.abs() > 59 {
                return Err(date_time(format!(
                    "Zone offset {name} not in valid range: value {value} is not in the range -59 to 59"
                )));
            }
        }
        check_offset(hours * 3600 + minutes * 60 + seconds).map(|offset| Value::obj(Zone::Offset(offset)))
    }
    b.class(types::ZONE_OFFSET)
        .constant("ZoneOffset UTC", || Value::obj(Zone::UTC))
        .constant("ZoneOffset MIN", || Value::obj(Zone::Offset(-64_800)))
        .constant("ZoneOffset MAX", || Value::obj(Zone::Offset(64_800)))
        .fixed("ZoneOffset from(TemporalAccessor)", |_, a| {
            let at = own(&a[0])?;
            let offset = at.offset().map(|offset| Value::obj(Zone::Offset(offset)));
            offset.ok_or_else(|| at.unobtainable(types::ZONE_OFFSET))
        })
        .fixed("ZoneOffset of(String)", |_, a| Ok(Value::obj(Zone::Offset(read_offset(a[0].as_str()?)?))))
        .fixed("ZoneOffset ofHours(int)", |_, a| made(a))
        .fixed("ZoneOffset ofHoursMinutes(int, int)", |_, a| made(a))
        .fixed("ZoneOffset ofHoursMinutesSeconds(int, int, int)", |_, a| made(a))
        .fixed("ZoneOffset ofTotalSeconds(int)", |_, a| {
            Ok(Value::obj(Zone::Offset(check_offset(a[0].to_i64())?)))
        })
        .method("int compareTo(def)", |_, a| Ok(Value::Int(zone_offset(&a[1])? - zone_offset(&a[0])?)))
        .method("int getTotalSeconds()", |_, a| Ok(Value::Int(zone_offset(&a[0])?)));
}

/// The rules of a zone.
struct Rules(Zone);

impl Object for Rules {
    fn class(&self) -> ClassId {
        types::RULES
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let now = self.0.standard_offset_at(super::time::now());
        out.push(&format!("ZoneRules[currentStandardOffset={}]", zone::show_offset(now)))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Rules>().is_some_and(|other| self.0 == other.0)
    }
}

fn install_rules(b: &mut Builder) {
    fn own(value: &Value) -> Result<&Zone> {
        match value.as_obj::<Rules>() {
            Some(Rules(zone)) => Ok(zone),
            None => Err(wrong_class(value, ty::class(types::RULES))),
        }
    }
    b.class(types::RULES)
        .method("ZoneOffset getOffset(Instant)", |_, a| {
            Ok(Value::obj(Zone::Offset(own(&a[0])?.offset_at(instant(&a[1])?))))
        })
        .method("ZoneOffset getStandardOffset(Instant)", |_, a| {
            Ok(Value::obj(Zone::Offset(own(&a[0])?.standard_offset_at(instant(&a[1])?))))
        })
        .method("Duration getDaylightSavings(Instant)", |_, a| {
            let (zone, at) = (own(&a[0])?, instant(&a[1])?);
            Ok(spans::seconds(zone.offset_at(at) - zone.standard_offset_at(at)))
        })
        .method("boolean isDaylightSavings(Instant)", |_, a| {
            Ok(Value::Bool(own(&a[0])?.is_daylight_at(instant(&a[1])?)))
        })
        .method("boolean isFixedOffset()", |_, a| Ok(Value::Bool(own(&a[0])?.is_fixed())));
}

// Weeks.

/// `WeekFields`: the day weeks begin with, from 1 for Monday, and how many
/// days of a year its first week needs.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Weeks {
    first: i64,
    least: i64,
}

impl Object for Weeks {
    fn class(&self) -> ClassId {
        types::WEEK_FIELDS
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let day = crate::time::calendar::WEEKDAYS[self.first as usize - 1];
        out.push(&format!("WeekFields[{day},{}]", self.least))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Weeks>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        (self.first as i32 % 7) * 7 + self.least as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Counted {
    DayOfWeek,
    WeekOfMonth,
    WeekOfYear,
    WeekOfWeekBasedYear,
    WeekBasedYear,
}

/// A field that depends on how weeks are counted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WeekField {
    weeks: Weeks,
    counted: Counted,
}

impl Object for WeekField {
    fn class(&self) -> ClassId {
        types::TEMPORAL_FIELD
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&format!("{:?}[", self.counted))?;
        self.weeks.show(out)?;
        out.push("]")
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<WeekField>() == Some(self)
    }
}

impl WeekField {
    pub fn get(&self, at: &Temporal) -> Result<i64> {
        let weekday = (at.get(Field::DayOfWeek)? - self.weeks.first).rem_euclid(7) + 1;
        match self.counted {
            Counted::DayOfWeek => Ok(weekday),
            Counted::WeekOfMonth => Ok(self.week(at.get(Field::DayOfMonth)?, weekday)),
            Counted::WeekOfYear => Ok(self.week(at.get(Field::DayOfYear)?, weekday)),
            Counted::WeekOfWeekBasedYear => self.in_year(at, weekday).map(|(_, week)| week),
            Counted::WeekBasedYear => self.in_year(at, weekday).map(|(year, _)| year),
        }
    }

    /// The week a day of a month or year is in, 0 for days before the first.
    fn week(&self, day: i64, weekday: i64) -> i64 {
        (7 + self.offset(day, weekday) + day - 1) / 7
    }

    fn offset(&self, day: i64, weekday: i64) -> i64 {
        let start = (day - weekday).rem_euclid(7);
        if start + 1 > self.weeks.least { 7 - start } else { -start }
    }

    fn in_year(&self, at: &Temporal, weekday: i64) -> Result<(i64, i64)> {
        let (year, day) = (at.get(Field::Year)?, at.get(Field::DayOfYear)?);
        let week = self.week(day, weekday);
        if week == 0 {
            // It belongs to the last week of the year before.
            let last = at.plus(-day, Unit::Days)?;
            let weekday = (last.get(Field::DayOfWeek)? - self.weeks.first).rem_euclid(7) + 1;
            return Ok((year - 1, self.week(last.get(Field::DayOfYear)?, weekday)));
        }
        let length = 365 + i64::from(at.is_leap());
        let next = (7 + self.offset(day, weekday) + length + self.weeks.least - 1) / 7;
        Ok(if week >= next { (year + 1, week - next + 1) } else { (year, week) })
    }

    pub fn set(&self, at: &Temporal, value: i64) -> Result<Temporal> {
        let change = value.checked_sub(self.get(at)?).ok_or_else(crate::time::calendar::overflow)?;
        match self.counted {
            Counted::DayOfWeek => at.plus(change, Unit::Days),
            Counted::WeekBasedYear => at.plus(change.saturating_mul(52), Unit::Weeks),
            _ => at.plus(change, Unit::Weeks),
        }
    }
}

fn install_weeks(b: &mut Builder) {
    fn own(value: &Value) -> Result<Weeks> {
        value.as_obj::<Weeks>().copied().ok_or_else(|| wrong_class(value, ty::class(types::WEEK_FIELDS)))
    }
    macro_rules! counted {
        ($members:expr, $($name:literal $counted:ident)*) => {
            $members$(.method(concat!("TemporalField ", $name, "()"), |_, a| {
                Ok(Value::obj(WeekField { weeks: own(&a[0])?, counted: Counted::$counted }))
            }))*
        };
    }
    counted! {
        b.class(types::WEEK_FIELDS),
        "dayOfWeek" DayOfWeek "weekBasedYear" WeekBasedYear "weekOfMonth" WeekOfMonth
        "weekOfWeekBasedYear" WeekOfWeekBasedYear "weekOfYear" WeekOfYear
    }
    .constant("WeekFields ISO", || Value::obj(Weeks { first: 1, least: 4 }))
    .constant("WeekFields SUNDAY_START", || Value::obj(Weeks { first: 7, least: 1 }))
    .constant("TemporalUnit WEEK_BASED_YEARS", || Value::obj(Unit::WeekBasedYears))
    .fixed("WeekFields of(DayOfWeek, int)", |_, a| {
        let (first, least) = (super::time::own(&a[0])?.get(Field::DayOfWeek)?, a[1].to_i64());
        if !(1..=7).contains(&least) {
            return Err(illegal_argument("Minimal number of days is invalid"));
        }
        Ok(Value::obj(Weeks { first, least }))
    })
    .fixed("WeekFields of(Locale)", |_, a| {
        let locale = a[0].as_obj::<Locale>().ok_or_else(|| null_pointer("locale"))?;
        let (first, least) = locale.weeks();
        Ok(Value::obj(Weeks { first, least }))
    })
    .method("DayOfWeek getFirstDayOfWeek()", |_, a| {
        Ok(Value::obj(Temporal::Weekday(own(&a[0])?.first as u8)))
    })
    .method("int getMinimalDaysInFirstWeek()", |_, a| Ok(Value::Int(own(&a[0])?.least as i32)));
}

fn install_formatters(b: &mut Builder) {
    fn pattern(a: &[Value]) -> Result {
        let pattern = a[0].as_str().map_err(|_| null_pointer("pattern"))?;
        Formatter::pattern(pattern).map(Value::obj)
    }
    macro_rules! constants {
        ($members:expr, $($name:literal)*) => {
            $members$(.constant(concat!("DateTimeFormatter ", $name), || {
                Formatter::constant($name).map_or(Value::Null, Value::obj)
            }))*
        };
    }
    constants! {
        b.class(types::DATE_TIME_FORMATTER),
        "BASIC_ISO_DATE" "ISO_DATE" "ISO_DATE_TIME" "ISO_INSTANT" "ISO_LOCAL_DATE" "ISO_LOCAL_DATE_TIME"
        "ISO_LOCAL_TIME" "ISO_OFFSET_DATE" "ISO_OFFSET_DATE_TIME" "ISO_OFFSET_TIME" "ISO_ORDINAL_DATE" "ISO_TIME"
        "ISO_WEEK_DATE" "ISO_ZONED_DATE_TIME" "RFC_1123_DATE_TIME"
    }
    .fixed("DateTimeFormatter ofPattern(String)", |_, a| pattern(a))
    .fixed("DateTimeFormatter ofPattern(String, Locale)", |_, a| pattern(a))
    .method("String format(TemporalAccessor)", |_, a| {
        formatter(&a[0])?.format(own(&a[1])?).map(Value::str)
    })
    .method("ZoneId getZone()", |_, a| Ok(formatter(&a[0])?.zone.clone().map_or(Value::Null, Value::obj)))
    .method("Locale getLocale()", |_, _| Ok(Value::obj(Locale::new("en", "US"))))
    .method("TemporalAccessor parse(CharSequence)", |_, a| {
        let text = chars(&a[1]).map_err(|_| null_pointer("text"))?;
        formatter(&a[0])?.parse(text.as_str()).map(Value::obj)
    })
    // All names are English ones.
    .method("DateTimeFormatter withLocale(Locale)", |_, a| Ok(a[0].clone()))
    .method("DateTimeFormatter withZone(ZoneId)", |_, a| {
        let zone = if a[1].is_null() { None } else { Some(zone_of(&a[1])?.clone()) };
        Ok(Value::obj(Formatter { zone, ..formatter(&a[0])?.clone() }))
    });
}
