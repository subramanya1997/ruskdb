//! `java.time` for scripts: points in time, their fields, and arithmetic.

pub(crate) mod calendar;
pub(crate) mod format;
pub(crate) mod names;
pub(crate) mod parse;
pub(crate) mod zone;

use std::cmp::Ordering;

use crate::error::{Result, date_time, throw};
use crate::text::Out;
use crate::time::calendar::{
    DAY_NANOS, Date, DateTime, Instant, MAX_YEAR, MONTHS, Time, WEEKDAYS, is_leap, overflow, show_year,
    within,
};
use crate::time::zone::{Zone, show_offset};
use crate::types::{self, ClassId};
use crate::value::{Object, Value, hash_long};

/// Every class of `java.time` that stands for a point in time or part of one.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Temporal {
    Date(Date),
    Time(Time),
    DateTime(DateTime),
    Zoned(DateTime, i32, Zone),
    Offset(DateTime, i32),
    Instant(Instant),
    Year(i32),
    YearMonth(i32, u8),
    /// From 1 for Monday.
    Weekday(u8),
    Month(u8),
    /// What a formatter read, before anybody asked for a class.
    Parsed(Box<parse::Parsed>),
}

/// `ChronoField` and `IsoFields`, with the names both have in Java.
macro_rules! fields {
    ($($name:ident $constant:literal $shown:literal $low:literal $high:literal;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub(crate) enum Field { $($name),* }

        impl Field {
            pub const ALL: &[Field] = &[$(Field::$name),*];
            /// Constant, name in messages, and range.
            fn about(self) -> (&'static str, &'static str, i64, i64) {
                match self { $(Field::$name => ($constant, $shown, $low, $high)),* }
            }
        }
    };
}

fields! {
    NanoOfSecond "NANO_OF_SECOND" "NanoOfSecond" 0 999_999_999;
    NanoOfDay "NANO_OF_DAY" "NanoOfDay" 0 86_399_999_999_999;
    MicroOfSecond "MICRO_OF_SECOND" "MicroOfSecond" 0 999_999;
    MicroOfDay "MICRO_OF_DAY" "MicroOfDay" 0 86_399_999_999;
    MilliOfSecond "MILLI_OF_SECOND" "MilliOfSecond" 0 999;
    MilliOfDay "MILLI_OF_DAY" "MilliOfDay" 0 86_399_999;
    SecondOfMinute "SECOND_OF_MINUTE" "SecondOfMinute" 0 59;
    SecondOfDay "SECOND_OF_DAY" "SecondOfDay" 0 86_399;
    MinuteOfHour "MINUTE_OF_HOUR" "MinuteOfHour" 0 59;
    MinuteOfDay "MINUTE_OF_DAY" "MinuteOfDay" 0 1_439;
    HourOfAmPm "HOUR_OF_AMPM" "HourOfAmPm" 0 11;
    ClockHourOfAmPm "CLOCK_HOUR_OF_AMPM" "ClockHourOfAmPm" 1 12;
    HourOfDay "HOUR_OF_DAY" "HourOfDay" 0 23;
    ClockHourOfDay "CLOCK_HOUR_OF_DAY" "ClockHourOfDay" 1 24;
    AmPmOfDay "AMPM_OF_DAY" "AmPmOfDay" 0 1;
    DayOfWeek "DAY_OF_WEEK" "DayOfWeek" 1 7;
    AlignedDayOfWeekInMonth "ALIGNED_DAY_OF_WEEK_IN_MONTH" "AlignedDayOfWeekInMonth" 1 7;
    AlignedDayOfWeekInYear "ALIGNED_DAY_OF_WEEK_IN_YEAR" "AlignedDayOfWeekInYear" 1 7;
    DayOfMonth "DAY_OF_MONTH" "DayOfMonth" 1 31;
    DayOfYear "DAY_OF_YEAR" "DayOfYear" 1 366;
    EpochDay "EPOCH_DAY" "EpochDay" -365_243_219_162 365_241_780_471;
    AlignedWeekOfMonth "ALIGNED_WEEK_OF_MONTH" "AlignedWeekOfMonth" 1 5;
    AlignedWeekOfYear "ALIGNED_WEEK_OF_YEAR" "AlignedWeekOfYear" 1 53;
    MonthOfYear "MONTH_OF_YEAR" "MonthOfYear" 1 12;
    ProlepticMonth "PROLEPTIC_MONTH" "ProlepticMonth" -11_999_999_988 11_999_999_999;
    YearOfEra "YEAR_OF_ERA" "YearOfEra" 1 1_000_000_000;
    Year "YEAR" "Year" -999_999_999 999_999_999;
    Era "ERA" "Era" 0 1;
    InstantSeconds "INSTANT_SECONDS" "InstantSeconds" -9_223_372_036_854_775_808 9_223_372_036_854_775_807;
    OffsetSeconds "OFFSET_SECONDS" "OffsetSeconds" -64_800 64_800;
    QuarterOfYear "QUARTER_OF_YEAR" "QuarterOfYear" 1 4;
    DayOfQuarter "DAY_OF_QUARTER" "DayOfQuarter" 1 92;
    WeekOfWeekBasedYear "WEEK_OF_WEEK_BASED_YEAR" "WeekOfWeekBasedYear" 1 53;
    WeekBasedYear "WEEK_BASED_YEAR" "WeekBasedYear" -999_999_999 999_999_999;
}

impl Field {
    pub fn constant(self) -> &'static str {
        self.about().0
    }

    pub fn name(self) -> &'static str {
        self.about().1
    }

    /// Lowest and highest value there can be.
    pub fn range(self) -> (i64, i64) {
        let about = self.about();
        (about.2, about.3)
    }

    /// The unit it counts, and the one after which it begins anew.
    pub fn units(self) -> (Unit, Unit) {
        match self {
            Field::NanoOfSecond => (Unit::Nanos, Unit::Seconds),
            Field::NanoOfDay => (Unit::Nanos, Unit::Days),
            Field::MicroOfSecond => (Unit::Micros, Unit::Seconds),
            Field::MicroOfDay => (Unit::Micros, Unit::Days),
            Field::MilliOfSecond => (Unit::Millis, Unit::Seconds),
            Field::MilliOfDay => (Unit::Millis, Unit::Days),
            Field::SecondOfMinute => (Unit::Seconds, Unit::Minutes),
            Field::SecondOfDay => (Unit::Seconds, Unit::Days),
            Field::MinuteOfHour => (Unit::Minutes, Unit::Hours),
            Field::MinuteOfDay => (Unit::Minutes, Unit::Days),
            Field::HourOfAmPm | Field::ClockHourOfAmPm => (Unit::Hours, Unit::HalfDays),
            Field::HourOfDay | Field::ClockHourOfDay => (Unit::Hours, Unit::Days),
            Field::AmPmOfDay => (Unit::HalfDays, Unit::Days),
            Field::DayOfWeek | Field::AlignedDayOfWeekInMonth | Field::AlignedDayOfWeekInYear => {
                (Unit::Days, Unit::Weeks)
            }
            Field::DayOfMonth => (Unit::Days, Unit::Months),
            Field::DayOfYear => (Unit::Days, Unit::Years),
            Field::EpochDay => (Unit::Days, Unit::Forever),
            Field::AlignedWeekOfMonth => (Unit::Weeks, Unit::Months),
            Field::AlignedWeekOfYear => (Unit::Weeks, Unit::Years),
            Field::MonthOfYear => (Unit::Months, Unit::Years),
            Field::ProlepticMonth => (Unit::Months, Unit::Forever),
            Field::YearOfEra | Field::Year => (Unit::Years, Unit::Forever),
            Field::Era => (Unit::Eras, Unit::Forever),
            Field::InstantSeconds | Field::OffsetSeconds => (Unit::Seconds, Unit::Forever),
            Field::QuarterOfYear => (Unit::QuarterYears, Unit::Years),
            Field::DayOfQuarter => (Unit::Days, Unit::QuarterYears),
            Field::WeekOfWeekBasedYear => (Unit::Weeks, Unit::WeekBasedYears),
            Field::WeekBasedYear => (Unit::WeekBasedYears, Unit::Forever),
        }
    }

    pub fn check(self, value: i64) -> Result<i64> {
        let (_, name, low, high) = self.about();
        within(name, value, low, high)
    }

    pub fn is_time(self) -> bool {
        (self as u8) < Field::DayOfWeek as u8
    }

    pub fn is_date(self) -> bool {
        !self.is_time() && !matches!(self, Field::InstantSeconds | Field::OffsetSeconds)
    }

    /// Those of `IsoFields` are not among `ChronoField`'s.
    pub fn is_chrono(self) -> bool {
        (self as u8) < Field::QuarterOfYear as u8
    }

    pub fn unsupported(self) -> crate::error::Thrown {
        throw(types::UNSUPPORTED_TEMPORAL, format!("Unsupported field: {}", self.name()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Unit {
    Nanos,
    Micros,
    Millis,
    Seconds,
    Minutes,
    Hours,
    HalfDays,
    Days,
    Weeks,
    Months,
    Years,
    Decades,
    Centuries,
    Millennia,
    Eras,
    Forever,
    /// Of `IsoFields`.
    QuarterYears,
    WeekBasedYears,
}

impl Unit {
    pub const ALL: &[(Unit, &str, &str)] = &[
        (Unit::Nanos, "NANOS", "Nanos"),
        (Unit::Micros, "MICROS", "Micros"),
        (Unit::Millis, "MILLIS", "Millis"),
        (Unit::Seconds, "SECONDS", "Seconds"),
        (Unit::Minutes, "MINUTES", "Minutes"),
        (Unit::Hours, "HOURS", "Hours"),
        (Unit::HalfDays, "HALF_DAYS", "HalfDays"),
        (Unit::Days, "DAYS", "Days"),
        (Unit::Weeks, "WEEKS", "Weeks"),
        (Unit::Months, "MONTHS", "Months"),
        (Unit::Years, "YEARS", "Years"),
        (Unit::Decades, "DECADES", "Decades"),
        (Unit::Centuries, "CENTURIES", "Centuries"),
        (Unit::Millennia, "MILLENNIA", "Millennia"),
        (Unit::Eras, "ERAS", "Eras"),
        (Unit::Forever, "FOREVER", "Forever"),
        (Unit::QuarterYears, "QUARTER_YEARS", "QuarterYears"),
        (Unit::WeekBasedYears, "WEEK_BASED_YEARS", "WeekBasedYears"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL[self as usize].2
    }

    pub fn constant(self) -> &'static str {
        Self::ALL[self as usize].1
    }

    /// Length in nanoseconds, for units of the same length always.
    pub fn nanos(self) -> Option<i64> {
        Some(match self {
            Unit::Nanos => 1,
            Unit::Micros => 1_000,
            Unit::Millis => 1_000_000,
            Unit::Seconds => 1_000_000_000,
            Unit::Minutes => 60_000_000_000,
            Unit::Hours => 3_600_000_000_000,
            Unit::HalfDays => DAY_NANOS / 2,
            _ => return None,
        })
    }

    fn days(self) -> Option<i64> {
        match self {
            Unit::Days => Some(1),
            Unit::Weeks => Some(7),
            _ => None,
        }
    }

    fn months(self) -> Option<i64> {
        Some(match self {
            Unit::Months => 1,
            Unit::QuarterYears => 3,
            Unit::Years | Unit::WeekBasedYears => 12,
            Unit::Decades => 120,
            Unit::Centuries => 1_200,
            Unit::Millennia => 12_000,
            _ => return None,
        })
    }

    /// Seconds in a unit, with a year of 365.2425 days.
    pub fn estimate(self) -> i64 {
        match (self.nanos(), self.days(), self.months()) {
            (Some(nanos), ..) => nanos / 1_000_000_000,
            _ if self == Unit::Eras => 31_556_952_000_000_000,
            (_, Some(days), _) => days * 86_400,
            (.., Some(months)) => months * 31_556_952 / 12,
            _ => i64::MAX,
        }
    }

    pub fn unsupported(self) -> crate::error::Thrown {
        throw(types::UNSUPPORTED_TEMPORAL, format!("Unsupported unit: {}", self.name()))
    }
}

impl Temporal {
    pub fn date(&self) -> Option<Date> {
        match self {
            Temporal::Date(date) => Some(*date),
            Temporal::DateTime(at) | Temporal::Zoned(at, ..) | Temporal::Offset(at, _) => Some(at.date),
            Temporal::Parsed(parsed) => parsed.date,
            _ => None,
        }
    }

    pub fn time(&self) -> Option<Time> {
        match self {
            Temporal::Time(time) => Some(*time),
            Temporal::DateTime(at) | Temporal::Zoned(at, ..) | Temporal::Offset(at, _) => Some(at.time),
            Temporal::Parsed(parsed) => parsed.time,
            _ => None,
        }
    }

    pub fn offset(&self) -> Option<i32> {
        match self {
            Temporal::Zoned(_, offset, _) | Temporal::Offset(_, offset) => Some(*offset),
            Temporal::Parsed(parsed) => parsed.offset,
            _ => None,
        }
    }

    pub fn zone(&self) -> Option<Zone> {
        match self {
            Temporal::Zoned(.., zone) => Some(zone.clone()),
            Temporal::Offset(_, offset) => Some(Zone::Offset(*offset)),
            Temporal::Parsed(parsed) => parsed.zone.clone().or(parsed.offset.map(Zone::Offset)),
            _ => None,
        }
    }

    pub fn instant(&self) -> Result<Option<Instant>> {
        match self {
            Temporal::Instant(at) => Ok(Some(*at)),
            Temporal::Zoned(at, offset, _) | Temporal::Offset(at, offset) => {
                instant_of(*at, *offset).map(Some)
            }
            Temporal::Parsed(parsed) => parsed.instant(),
            _ => Ok(None),
        }
    }

    pub fn at_zone(at: Instant, zone: Zone) -> Result<Temporal> {
        let offset = zone.offset_at(at);
        let local = DateTime::from_seconds(at.seconds + offset as i64, at.nanos)?;
        Ok(Temporal::Zoned(local, offset, zone))
    }

    pub fn local_at_zone(local: DateTime, zone: Zone, preferred: Option<i32>) -> Result<Temporal> {
        let (local, offset) = zone.resolve(local, preferred)?;
        Ok(Temporal::Zoned(local, offset, zone))
    }

    pub fn get(&self, field: Field) -> Result<i64> {
        self.find(field)?.ok_or_else(|| field.unsupported())
    }

    pub fn find(&self, field: Field) -> Result<Option<i64>> {
        Ok(match self {
            Temporal::Year(year) => match field {
                Field::Year | Field::YearOfEra | Field::Era => year_field(*year, field),
                _ => None,
            },
            Temporal::YearMonth(year, month) => match field {
                Field::MonthOfYear => Some(*month as i64),
                Field::ProlepticMonth => Some(*year as i64 * 12 + *month as i64 - 1),
                Field::QuarterOfYear => Some((*month as i64 + 2) / 3),
                _ => year_field(*year, field),
            },
            Temporal::Weekday(day) => (field == Field::DayOfWeek).then_some(*day as i64),
            Temporal::Month(month) => match field {
                Field::MonthOfYear => Some(*month as i64),
                Field::QuarterOfYear => Some((*month as i64 + 2) / 3),
                _ => None,
            },
            Temporal::Instant(at) => match field {
                Field::InstantSeconds => Some(at.seconds),
                Field::NanoOfSecond => Some(at.nanos as i64),
                Field::MicroOfSecond => Some(at.nanos as i64 / 1_000),
                Field::MilliOfSecond => Some(at.nanos as i64 / 1_000_000),
                _ => None,
            },
            _ => match field {
                Field::OffsetSeconds => self.offset().map(i64::from),
                Field::InstantSeconds => self.instant()?.map(|at| at.seconds),
                _ if field.is_time() => self.time().map(|t| time_field(t, field)),
                _ => {
                    let from_date = self.date().and_then(|d| date_field(d, field));
                    match self {
                        Temporal::Parsed(parsed) if from_date.is_none() => parsed.get(field),
                        _ => from_date,
                    }
                }
            },
        })
    }

    fn with_date(&self, date: Date) -> Result<Temporal> {
        self.with_local(DateTime { date, time: self.time().unwrap_or(Time(0)) })
    }

    /// The same kind of thing with another date and time.
    fn with_local(&self, local: DateTime) -> Result<Temporal> {
        Ok(match self {
            Temporal::Date(_) => Temporal::Date(local.date),
            Temporal::Time(_) => Temporal::Time(local.time),
            Temporal::Zoned(_, offset, zone) => Self::local_at_zone(local, zone.clone(), Some(*offset))?,
            Temporal::Offset(_, offset) => Temporal::Offset(local, *offset),
            _ => Temporal::DateTime(local),
        })
    }

    /// The date and time, as far as it has them.
    fn local(&self) -> DateTime {
        let epoch = Date { year: 1970, month: 1, day: 1 };
        DateTime { date: self.date().unwrap_or(epoch), time: self.time().unwrap_or(Time(0)) }
    }

    pub fn with(&self, field: Field, value: i64) -> Result<Temporal> {
        // Whether the field is there at all comes before its range.
        self.get(field)?;
        match self {
            Temporal::Instant(at) => {
                field.check(value)?;
                return Ok(Temporal::Instant(match field {
                    Field::InstantSeconds => Instant::new(value, at.nanos as i64)?,
                    Field::NanoOfSecond => Instant { nanos: value as u32, ..*at },
                    Field::MicroOfSecond => Instant { nanos: value as u32 * 1_000, ..*at },
                    _ => Instant { nanos: value as u32 * 1_000_000, ..*at },
                }));
            }
            Temporal::Year(year) => {
                let date = with_date_field(Date { year: *year, month: 1, day: 1 }, field, value)?;
                return Ok(Temporal::Year(date.year));
            }
            Temporal::YearMonth(year, month) => {
                let date = with_date_field(Date { year: *year, month: *month, day: 1 }, field, value)?;
                return Ok(Temporal::YearMonth(date.year, date.month));
            }
            Temporal::Weekday(_) | Temporal::Month(_) | Temporal::Parsed(_) => {
                return Err(field.unsupported());
            }
            _ => {}
        }
        match (field, self) {
            (Field::OffsetSeconds, Temporal::Offset(local, _)) => {
                Ok(Temporal::Offset(*local, field.check(value)? as i32))
            }
            (Field::OffsetSeconds, Temporal::Zoned(local, _, zone)) => {
                Self::local_at_zone(*local, zone.clone(), Some(field.check(value)? as i32))
            }
            (Field::InstantSeconds, Temporal::Zoned(local, _, zone)) => {
                Self::at_zone(Instant::new(value, local.time.nano())?, zone.clone())
            }
            (Field::InstantSeconds, Temporal::Offset(local, offset)) => {
                let shifted = value.checked_add(*offset as i64).ok_or_else(overflow)?;
                Ok(Temporal::Offset(DateTime::from_seconds(shifted, local.time.nano() as u32)?, *offset))
            }
            _ => {
                let mut local = self.local();
                if field.is_time() {
                    local.time = with_time_field(local.time, field, value)?;
                } else {
                    local.date = with_date_field(local.date, field, value)?;
                }
                self.with_local(local)
            }
        }
    }

    pub fn plus(&self, amount: i64, unit: Unit) -> Result<Temporal> {
        if let Some(nanos) = unit.nanos() {
            return self.plus_nanos(amount as i128 * nanos as i128).ok_or_else(|| unit.unsupported())?;
        }
        let far = |factor: i64| amount.checked_mul(factor).ok_or_else(overflow);
        match (self, unit.days(), unit.months()) {
            // An instant only knows days of 24 hours.
            (Temporal::Instant(at), Some(1), _) => {
                at.plus_nanos(amount as i128 * DAY_NANOS as i128).map(Temporal::Instant)
            }
            (Temporal::Year(year), _, Some(months)) if months >= 12 => {
                let year = (*year as i64).checked_add(far(months / 12)?).ok_or_else(overflow)?;
                Ok(Temporal::Year(within("Year", year, -(MAX_YEAR as i64), MAX_YEAR as i64)? as i32))
            }
            (Temporal::YearMonth(year, month), _, Some(months)) if unit != Unit::QuarterYears => {
                let date = Date { year: *year, month: *month, day: 1 }.plus_months(far(months)?)?;
                Ok(Temporal::YearMonth(date.year, date.month))
            }
            (_, days, months) => {
                let Some(date) = self.date().filter(|_| !matches!(self, Temporal::Parsed(_))) else {
                    return Err(unit.unsupported());
                };
                match (days, months) {
                    (Some(days), _) => self.with_date(date.plus_days(far(days)?)?),
                    (_, Some(months)) => self.with_date(date.plus_months(far(months)?)?),
                    _ if unit == Unit::Eras => {
                        let era = date_field(date, Field::Era).unwrap_or(1);
                        self.with(Field::Era, era.checked_add(amount).ok_or_else(overflow)?)
                    }
                    _ => Err(unit.unsupported()),
                }
            }
        }
    }

    /// `None` if it has no time of day.
    fn plus_nanos(&self, nanos: i128) -> Option<Result<Temporal>> {
        Some(match self {
            Temporal::Time(time) => {
                let sum = (time.0 as i128 + nanos).rem_euclid(DAY_NANOS as i128);
                Ok(Temporal::Time(Time(sum as i64)))
            }
            Temporal::DateTime(at) => at.plus_nanos(nanos).map(Temporal::DateTime),
            Temporal::Offset(at, offset) => at.plus_nanos(nanos).map(|at| Temporal::Offset(at, *offset)),
            Temporal::Instant(at) => at.plus_nanos(nanos).map(Temporal::Instant),
            // Hours pass on the clock of the universe, not on the wall.
            Temporal::Zoned(at, offset, zone) => instant_of(*at, *offset)
                .and_then(|at| at.plus_nanos(nanos))
                .and_then(|at| Self::at_zone(at, zone.clone())),
            _ => return None,
        })
    }

    /// Whole units from this to another point in time.
    pub fn until(&self, end: &Temporal, unit: Unit) -> Result<i64> {
        let end = end.converted_like(self)?;
        if let (Temporal::Instant(a), Temporal::Instant(b)) = (self, &end) {
            return match unit.nanos().or((unit == Unit::Days).then_some(DAY_NANOS)) {
                Some(nanos) => i64::try_from((b.nanos() - a.nanos()) / nanos as i128).map_err(|_| overflow()),
                None => Err(unit.unsupported()),
            };
        }
        match (self, &end) {
            (Temporal::Year(a), Temporal::Year(b)) => match unit.months() {
                Some(months) if months >= 12 => Ok((*b as i64 - *a as i64) / (months / 12)),
                _ => Err(unit.unsupported()),
            },
            (Temporal::YearMonth(y, m), Temporal::YearMonth(y2, m2)) => match unit.months() {
                Some(months) => Ok((*y2 as i64 * 12 + *m2 as i64 - *y as i64 * 12 - *m as i64) / months),
                None => Err(unit.unsupported()),
            },
            (Temporal::Date(a), Temporal::Date(b)) => dates_until(*a, *b, unit),
            (Temporal::Time(a), Temporal::Time(b)) => match unit.nanos() {
                Some(nanos) => Ok((b.0 - a.0) / nanos),
                None => Err(unit.unsupported()),
            },
            _ => {
                let (a, b) = (self.local(), end.local());
                if let Some(nanos) = unit.nanos() {
                    let offsets = self.offset().unwrap_or(0) as i128 - end.offset().unwrap_or(0) as i128;
                    let total = b.nanos() - a.nanos() + offsets * 1_000_000_000;
                    return i64::try_from(total / nanos as i128).map_err(|_| overflow());
                }
                // A day that is not over does not count.
                let mut last = b.date;
                if last > a.date && b.time < a.time {
                    last = last.plus_days(-1)?;
                } else if last < a.date && b.time > a.time {
                    last = last.plus_days(1)?;
                }
                dates_until(a.date, last, unit)
            }
        }
    }

    /// The same point in time as the class of another.
    fn converted_like(&self, model: &Temporal) -> Result<Temporal> {
        let end = self.to_class(model.class())?;
        Ok(match (model, end) {
            // Both sides are looked at on the clock of the first.
            (Temporal::Zoned(.., zone), Temporal::Zoned(at, offset, _)) => {
                Self::at_zone(instant_of(at, offset)?, zone.clone())?
            }
            (Temporal::Offset(_, own), Temporal::Offset(at, offset)) => {
                let moved = at.plus_nanos((*own as i128 - offset as i128) * 1_000_000_000)?;
                Temporal::Offset(moved, *own)
            }
            (_, end) => end,
        })
    }

    /// What `LocalDate.from(x)` and the like do.
    pub fn to_class(&self, class: ClassId) -> Result<Temporal> {
        let missing = || {
            let error = self.unobtainable(class);
            // Classes made of others say which of those is not there.
            match class {
                types::LOCAL_DATE_TIME if self.date().is_some() => {
                    error.because(&self.unobtainable(types::LOCAL_TIME))
                }
                types::LOCAL_DATE_TIME => error.because(&self.unobtainable(types::LOCAL_DATE)),
                types::ZONED_DATE_TIME if self.zone().is_none() => {
                    error.because(&self.unobtainable(types::ZONE_ID))
                }
                types::OFFSET_DATE_TIME => error.because(&self.unobtainable(types::ZONE_OFFSET)),
                types::INSTANT => error.because(&Field::InstantSeconds.unsupported()),
                _ => error,
            }
        };
        let local = || Some(DateTime { date: self.date()?, time: self.time()? });
        if self.class() == class {
            return Ok(self.clone());
        }
        let found = match class {
            types::LOCAL_DATE => self.date().map(Temporal::Date),
            types::LOCAL_TIME => self.time().map(Temporal::Time),
            types::LOCAL_DATE_TIME => local().map(Temporal::DateTime),
            types::INSTANT => self.instant()?.map(Temporal::Instant),
            types::ZONED_DATE_TIME => match (self.zone(), self.instant()?, local()) {
                (Some(zone), Some(at), _) => Some(Self::at_zone(at, zone)?),
                (Some(zone), None, Some(local)) => Some(Self::local_at_zone(local, zone, None)?),
                _ => None,
            },
            types::OFFSET_DATE_TIME => match (self.offset(), local(), self.instant()?) {
                (Some(offset), Some(local), _) => Some(Temporal::Offset(local, offset)),
                (Some(offset), None, Some(at)) => {
                    let local = DateTime::from_seconds(at.seconds + offset as i64, at.nanos)?;
                    Some(Temporal::Offset(local, offset))
                }
                _ => None,
            },
            types::YEAR => self.find(Field::Year)?.map(|y| Temporal::Year(y as i32)),
            types::YEAR_MONTH => match (self.find(Field::Year)?, self.find(Field::MonthOfYear)?) {
                (Some(y), Some(m)) => Some(Temporal::YearMonth(y as i32, m as u8)),
                _ => None,
            },
            types::DAY_OF_WEEK => self.find(Field::DayOfWeek)?.map(|d| Temporal::Weekday(d as u8)),
            types::MONTH => self.find(Field::MonthOfYear)?.map(|m| Temporal::Month(m as u8)),
            _ => None,
        };
        found.ok_or_else(missing)
    }

    pub fn unobtainable(&self, class: ClassId) -> crate::error::Thrown {
        let from = match self {
            Temporal::Parsed(_) => "java.time.format.Parsed",
            _ => self.class().name(),
        };
        let to = class.name().rsplit('.').next().unwrap_or_default();
        date_time(format!(
            "Unable to obtain {to} from TemporalAccessor: {} of type {from}",
            self.show_plain()
        ))
    }

    pub fn truncated(&self, unit: Unit) -> Result<Temporal> {
        let nanos = match unit {
            Unit::Days => DAY_NANOS,
            _ => unit.nanos().ok_or_else(|| {
                throw(types::UNSUPPORTED_TEMPORAL, "Unit is too large to be used for truncation")
            })?,
        };
        if let Temporal::Instant(at) = self {
            let within_day = at.nanos().rem_euclid(DAY_NANOS as i128);
            return at.plus_nanos(-(within_day % nanos as i128)).map(Temporal::Instant);
        }
        let mut local = self.local();
        local.time = Time(local.time.0 / nanos * nanos);
        self.with_local(local)
    }

    pub fn is_leap(&self) -> bool {
        match self {
            Temporal::Year(year) | Temporal::YearMonth(year, _) => is_leap(*year as i64),
            _ => self.date().is_some_and(Date::is_leap),
        }
    }

    fn show_plain(&self) -> String {
        match self {
            Temporal::Date(date) => date.to_string(),
            Temporal::Time(time) => time.show(),
            Temporal::DateTime(at) => at.to_string(),
            Temporal::Offset(at, offset) => format!("{at}{}", show_offset(*offset)),
            Temporal::Zoned(at, offset, Zone::Offset(_)) => format!("{at}{}", show_offset(*offset)),
            Temporal::Zoned(at, offset, zone) => format!("{at}{}[{}]", show_offset(*offset), zone.id()),
            Temporal::Instant(at) => at.show(),
            Temporal::Year(year) => year.to_string(),
            Temporal::YearMonth(year, month) => format!("{}-{month:02}", show_year(*year)),
            Temporal::Weekday(day) => WEEKDAYS[*day as usize - 1].to_string(),
            Temporal::Month(month) => MONTHS[*month as usize - 1].to_string(),
            Temporal::Parsed(parsed) => parsed.show(),
        }
    }

    /// Before, at the same time, or after, for points of the same kind.
    pub fn order(&self, other: &Temporal) -> Option<Ordering> {
        Some(match (self, other) {
            (Temporal::Date(a), Temporal::Date(b)) => a.cmp(b),
            (Temporal::Time(a), Temporal::Time(b)) => a.cmp(b),
            (Temporal::DateTime(a), Temporal::DateTime(b)) => a.cmp(b),
            (Temporal::Instant(a), Temporal::Instant(b)) => a.cmp(b),
            (Temporal::Year(a), Temporal::Year(b)) => a.cmp(b),
            (Temporal::YearMonth(y, m), Temporal::YearMonth(y2, m2)) => (y, m).cmp(&(y2, m2)),
            (Temporal::Weekday(a), Temporal::Weekday(b)) | (Temporal::Month(a), Temporal::Month(b)) => {
                a.cmp(b)
            }
            (Temporal::Zoned(a, o, _), Temporal::Zoned(b, p, _))
            | (Temporal::Offset(a, o), Temporal::Offset(b, p)) => {
                (a.nanos() - *o as i128 * 1_000_000_000).cmp(&(b.nanos() - *p as i128 * 1_000_000_000))
            }
            _ => return None,
        })
    }
}

fn instant_of(local: DateTime, offset: i32) -> Result<Instant> {
    Instant::new(local.seconds() - offset as i64, local.time.nano())
}

fn dates_until(a: Date, b: Date, unit: Unit) -> Result<i64> {
    match (unit.days(), unit.months()) {
        (Some(days), _) => Ok((b.epoch_day() - a.epoch_day()) / days),
        (_, Some(months)) => Ok(a.months_until(b) / months),
        _ if unit == Unit::Eras => Ok(i64::from(b.year > 0) - i64::from(a.year > 0)),
        _ => Err(unit.unsupported()),
    }
}

fn year_field(year: i32, field: Field) -> Option<i64> {
    let year = year as i64;
    match field {
        Field::Year => Some(year),
        Field::YearOfEra => Some(if year > 0 { year } else { 1 - year }),
        Field::Era => Some(i64::from(year > 0)),
        _ => None,
    }
}

fn date_field(date: Date, field: Field) -> Option<i64> {
    let (day, year_day) = (date.day as i64, date.day_of_year());
    let quarter = (date.month as i64 + 2) / 3;
    Some(match field {
        Field::DayOfWeek => date.weekday(),
        Field::DayOfMonth => day,
        Field::DayOfYear => year_day,
        Field::EpochDay => date.epoch_day(),
        Field::AlignedDayOfWeekInMonth => (day - 1) % 7 + 1,
        Field::AlignedDayOfWeekInYear => (year_day - 1) % 7 + 1,
        Field::AlignedWeekOfMonth => (day - 1) / 7 + 1,
        Field::AlignedWeekOfYear => (year_day - 1) / 7 + 1,
        Field::MonthOfYear => date.month as i64,
        Field::ProlepticMonth => date.proleptic_month(),
        Field::QuarterOfYear => quarter,
        Field::DayOfQuarter => {
            let start = Date { year: date.year, month: (quarter * 3 - 2) as u8, day: 1 };
            date.epoch_day() - start.epoch_day() + 1
        }
        Field::WeekOfWeekBasedYear => date.week().1,
        Field::WeekBasedYear => date.week().0,
        _ => return year_field(date.year, field),
    })
}

fn time_field(time: Time, field: Field) -> i64 {
    let (nanos, hour) = (time.0, time.hour());
    match field {
        Field::NanoOfSecond => time.nano(),
        Field::NanoOfDay => nanos,
        Field::MicroOfSecond => time.nano() / 1_000,
        Field::MicroOfDay => nanos / 1_000,
        Field::MilliOfSecond => time.nano() / 1_000_000,
        Field::MilliOfDay => nanos / 1_000_000,
        Field::SecondOfMinute => time.second(),
        Field::SecondOfDay => nanos / 1_000_000_000,
        Field::MinuteOfHour => time.minute(),
        Field::MinuteOfDay => nanos / 60_000_000_000,
        Field::HourOfAmPm => hour % 12,
        Field::ClockHourOfAmPm => (hour + 11) % 12 + 1,
        Field::ClockHourOfDay => (hour + 23) % 24 + 1,
        Field::AmPmOfDay => hour / 12,
        _ => hour,
    }
}

fn with_date_field(date: Date, field: Field, value: i64) -> Result<Date> {
    field.check(value)?;
    let year = date.year as i64;
    match field {
        Field::Year => date.plus_months((value - year) * 12),
        Field::YearOfEra => date.plus_months((if year > 0 { value } else { 1 - value } - year) * 12),
        Field::Era if value == i64::from(year > 0) => Ok(date),
        Field::Era => date.plus_months((1 - 2 * year) * 12),
        Field::MonthOfYear => date.plus_months(value - date.month as i64),
        Field::ProlepticMonth => date.plus_months(value - date.proleptic_month()),
        Field::QuarterOfYear => date.plus_months((value - (date.month as i64 + 2) / 3) * 3),
        Field::DayOfMonth => Date::new(year, date.month as i64, value),
        Field::DayOfYear => Date::from_year_day(year, value),
        Field::EpochDay => Date::from_epoch_day(value),
        Field::AlignedWeekOfMonth | Field::AlignedWeekOfYear | Field::WeekOfWeekBasedYear => {
            date.plus_days((value - date_field(date, field).unwrap_or(value)) * 7)
        }
        Field::WeekBasedYear => {
            let (_, week) = date.week();
            let fourth = Date::new(value, 1, 4)?;
            let start = fourth.epoch_day() - fourth.weekday() + 1;
            Date::from_epoch_day(start + (week - 1) * 7 + date.weekday() - 1)
        }
        _ => date.plus_days(value - date_field(date, field).unwrap_or(value)),
    }
}

fn with_time_field(time: Time, field: Field, value: i64) -> Result<Time> {
    field.check(value)?;
    let (hour, minute, second, nano) = (time.hour(), time.minute(), time.second(), time.nano());
    match field {
        Field::NanoOfDay => Ok(Time(value)),
        Field::MicroOfDay => Ok(Time(value * 1_000)),
        Field::MilliOfDay => Ok(Time(value * 1_000_000)),
        Field::NanoOfSecond => Time::new(hour, minute, second, value),
        Field::MicroOfSecond => Time::new(hour, minute, second, value * 1_000),
        Field::MilliOfSecond => Time::new(hour, minute, second, value * 1_000_000),
        Field::SecondOfMinute => Time::new(hour, minute, value, nano),
        Field::SecondOfDay => Ok(Time(value * 1_000_000_000 + nano)),
        Field::MinuteOfHour => Time::new(hour, value, second, nano),
        Field::MinuteOfDay => Time::new(value / 60, value % 60, second, nano),
        Field::HourOfAmPm => Time::new(hour / 12 * 12 + value, minute, second, nano),
        Field::ClockHourOfAmPm => Time::new(hour / 12 * 12 + value % 12, minute, second, nano),
        Field::ClockHourOfDay => Time::new(value % 24, minute, second, nano),
        Field::AmPmOfDay => Time::new(hour % 12 + value * 12, minute, second, nano),
        _ => Time::new(value, minute, second, nano),
    }
}

impl Object for Temporal {
    fn class(&self) -> ClassId {
        match self {
            Temporal::Date(_) => types::LOCAL_DATE,
            Temporal::Time(_) => types::LOCAL_TIME,
            Temporal::DateTime(_) => types::LOCAL_DATE_TIME,
            Temporal::Zoned(..) => types::ZONED_DATE_TIME,
            Temporal::Offset(..) => types::OFFSET_DATE_TIME,
            Temporal::Instant(_) => types::INSTANT,
            Temporal::Year(_) => types::YEAR,
            Temporal::YearMonth(..) => types::YEAR_MONTH,
            Temporal::Weekday(_) => types::DAY_OF_WEEK,
            Temporal::Month(_) => types::MONTH,
            Temporal::Parsed(_) => types::TEMPORAL_ACCESSOR,
        }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.show_plain())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Temporal>().is_some_and(|o| self == o)
    }

    fn hash_code(&self) -> i32 {
        let date = |d: &Date| (d.year & -2048) ^ ((d.year << 11) + ((d.month as i32) << 6) + d.day as i32);
        let time = |t: &Time| hash_long(t.0);
        let local = |at: &DateTime| date(&at.date) ^ time(&at.time);
        match self {
            Temporal::Date(d) => date(d),
            Temporal::Time(t) => time(t),
            Temporal::DateTime(at) => local(at),
            Temporal::Zoned(at, offset, _) => local(at) ^ offset,
            Temporal::Offset(at, offset) => local(at) ^ offset,
            Temporal::Instant(at) => hash_long(at.seconds).wrapping_add(51i32.wrapping_mul(at.nanos as i32)),
            Temporal::Year(year) => *year,
            Temporal::YearMonth(year, month) => year ^ ((*month as i32) << 27),
            Temporal::Weekday(n) | Temporal::Month(n) => *n as i32,
            Temporal::Parsed(_) => 0,
        }
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        let other = other.as_obj::<Temporal>()?;
        // Equal instants are ordered by what is on the clock.
        let tie = || self.local().cmp(&other.local());
        self.order(other).map(|order| order.then_with(tie))
    }
}
