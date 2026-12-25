//! From the fields a text gave to a moment: working out the date and time
//! they mean, refusing those that contradict each other, and filling in
//! what is missing.

use crate::civil::{self, Date, MAX_YEAR, SUNDAY_WEEKS, WeekRule};
use crate::parse::Fields;
use crate::pattern::Field::{self, *};
use crate::pattern::Item;
use crate::zone::TimeZone;

pub(crate) const LAST_NANO: i64 = 999_999_999;

/// A local date and time, and where its text said it is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Local {
    pub days: i64,
    pub second: i64,
    pub nano: i64,
    pub place: Place,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Place {
    Unstated,
    Offset(i32),
    Zone(TimeZone),
}

impl Local {
    /// Nanoseconds since the epoch, in `zone` if the text names none.
    pub fn instant(&self, zone: Option<&TimeZone>) -> i128 {
        let local = self.days * civil::DAY + self.second;
        let seconds = match (&self.place, zone) {
            (Place::Offset(offset), _) => local - i64::from(*offset),
            (Place::Zone(zone), _) => zone.seconds_at(local, None),
            // Elasticsearch gets here with a time in UTC, and keeps that
            // offset if the zone has it at this time.
            (Place::Unstated, Some(zone)) => zone.seconds_at(local, Some(0)),
            (Place::Unstated, None) => local,
        };
        i128::from(seconds) * 1_000_000_000 + i128::from(self.nano)
    }
}

/// Why fields make no date.
#[derive(Debug, PartialEq)]
pub(crate) enum Refusal {
    /// The text does not fit the format.
    Mismatch,
    /// It fits, but says something impossible.
    Invalid(String),
}

/// What to do with a day or hour that does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Overflow {
    Refuse,
    /// The 30th of February is the last day of the month, and hour 24 is
    /// the start of the next day.
    Clamp,
    /// The 30th of February is a day in March.
    Carry,
}

/// How the fields of a format are understood.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules {
    pub weeks: WeekRule,
    pub overflow: Overflow,
}

type Resolved<T> = Result<T, Refusal>;

/// What a pattern counts on when a text is to be completed with the last
/// moment it can mean, rather than the first.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Traits {
    day_of_year: bool,
    week: bool,
    half_day_hour: bool,
}

impl Traits {
    pub fn of(items: &[Item]) -> Traits {
        let mut traits = Traits::default();
        for item in items {
            match item {
                Item::Number { field: DayOfYear, .. } => traits.day_of_year = true,
                Item::Number { field: Week, .. } => traits.week = true,
                Item::Number { field: HalfDayHour | HalfDayClockHour, .. } => traits.half_day_hour = true,
                Item::Optional(items) => traits = traits.or(Traits::of(items)),
                Item::Padded { item, .. } => traits = traits.or(Traits::of(std::slice::from_ref(item))),
                _ => {}
            }
        }
        traits
    }

    fn or(self, other: Traits) -> Traits {
        Traits {
            day_of_year: self.day_of_year | other.day_of_year,
            week: self.week | other.week,
            half_day_hour: self.half_day_hour | other.half_day_hour,
        }
    }

    /// Sets the fields the text left out to the last moment of the day.
    /// The day itself is the first one possible.
    fn fill(self, fields: &mut Fields) {
        let mut default = |field: Field, value: i64| {
            if !fields.has(field) {
                let _ = fields.set(field, value);
            }
        };
        if self.day_of_year {
            default(DayOfYear, 1);
        } else if !self.week {
            default(Month, 1);
            default(Day, 1);
        }
        let has_era_year = fields.has(YearOfEra);
        let has_hour = fields.has(HalfDayClockHour);
        let mut default = |field: Field, value: i64| {
            if !fields.has(field) {
                let _ = fields.set(field, value);
            }
        };
        if self.half_day_hour {
            default(HalfDay, 1);
            if !has_hour {
                default(HalfDayHour, 11);
            }
        } else {
            default(Hour, 23);
        }
        default(Minute, 59);
        default(Second, 59);
        default(Nano, LAST_NANO);
        if has_era_year {
            default(Era, 1);
        }
    }
}

/// The date and time `fields` stand for. With `round_up`, missing parts of
/// the time are the last ones possible instead of the first.
pub(crate) fn resolve(mut fields: Fields, mut rules: Rules, round_up: Option<Traits>) -> Resolved<Local> {
    let weeks = rules.weeks;
    if let Some(traits) = round_up {
        // Here Elasticsearch is less strict.
        rules.overflow = Overflow::Clamp;
        traits.fill(&mut fields);
        fields.period = None;
    }
    year_of_era(&mut fields)?;
    let days = match overflowing_date(&mut fields, rules.overflow) {
        Some(days) => Some(days),
        None => stated_date(&mut fields, weeks)?,
    };
    // Hour 24 is the first one of the next day, which only matters if there
    // is a date.
    let next_day = rules.overflow == Overflow::Clamp && is_midnight(&fields);
    if next_day {
        fields.take(Hour);
        matches(fields.set(Hour, 0))?;
    }
    let time = stated_time(&mut fields)?;
    if let Some(days) = days {
        check_date(&fields, days, weeks)?;
    }
    if let Some((second, _)) = time {
        check_time(&fields, second)?;
    }
    let days = match days {
        Some(days) => days + i64::from(next_day),
        None => likely_date(&fields, weeks, time.is_some())?,
    };
    let (second, nano) = time.unwrap_or((0, 0));
    let place = match (fields.zone.take(), fields.get(Offset)) {
        (Some(zone), _) => Place::Zone(zone),
        (None, Some(offset)) => Place::Offset(offset as i32),
        (None, None) => Place::Unstated,
    };
    Ok(Local { days, second, nano, place })
}

/// The date and time in a certain year, for fields that say nothing of the
/// year. What counts are the month, the day of the month, which has to
/// exist in some month, and the time: neither the weekday nor the place.
pub(crate) fn resolve_in(year: i64, mut fields: Fields, rules: Rules) -> Resolved<Local> {
    if rules.overflow == Overflow::Clamp && is_midnight(&fields) {
        fields.take(Hour);
        matches(fields.set(Hour, 0))?;
    }
    let (second, nano) = match stated_time(&mut fields)? {
        Some((second, nano)) => {
            check_time(&fields, second)?;
            (second, nano)
        }
        None => (fields.get(Hour).unwrap_or(0) * 3600, fields.get(Nano).unwrap_or(0)),
    };
    let (month, day) = (fields.get(Month).unwrap_or(1), fields.get(Day).unwrap_or(1));
    within(Some(month), 1, 12)?;
    within(Some(day), 1, 31)?;
    let days = civil::days(year, month, day.min(civil::month_length(year, month)));
    Ok(Local { days, second, nano, place: Place::Unstated })
}

/// A date whose month or day is moved into range.
fn overflowing_date(fields: &mut Fields, overflow: Overflow) -> Option<i64> {
    let (year, month, day) = (fields.get(Year)?, fields.get(Month)?, fields.get(Day)?);
    if !(-MAX_YEAR..=MAX_YEAR).contains(&year) {
        return None;
    }
    match overflow {
        Overflow::Refuse => None,
        Overflow::Clamp => {
            if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
                return None;
            }
            fields.take(Day);
            let day = day.min(civil::month_length(year, month));
            fields.set(Day, day).then(|| civil::days(year, month, day))
        }
        Overflow::Carry => {
            fields.take(Month);
            fields.take(Day);
            fields.take(Year);
            let months = month - 1;
            let first = civil::days(year + months.div_euclid(12), months.rem_euclid(12) + 1, 1);
            Some(first + day - 1)
        }
    }
}

fn is_midnight(fields: &Fields) -> bool {
    fields.get(Hour) == Some(24)
        && [Minute, Second, Nano].iter().all(|&f| fields.get(f).is_none_or(|n| n == 0))
}

fn matches(matches: bool) -> Resolved<()> {
    if matches { Ok(()) } else { Err(Refusal::Mismatch) }
}

fn within(field: Option<i64>, from: i64, to: i64) -> Resolved<()> {
    matches(field.is_none_or(|n| (from..=to).contains(&n)))
}

/// The time, if the fields leave no gap from the hour down.
fn stated_time(fields: &mut Fields) -> Resolved<Option<(i64, i64)>> {
    if let Some(hour) = fields.take(ClockHour) {
        within(Some(hour), 1, 24)?;
        matches(fields.set(Hour, hour % 24))?;
    }
    if let Some(hour) = fields.take(HalfDayClockHour) {
        within(Some(hour), 1, 12)?;
        matches(fields.set(HalfDayHour, hour % 12))?;
    }
    within(fields.get(HalfDay), 0, 1)?;
    within(fields.get(HalfDayHour), 0, 11)?;
    if let (Some(half), Some(hour)) = (fields.get(HalfDay), fields.get(HalfDayHour)) {
        matches(fields.set(Hour, half * 12 + hour))?;
    }
    for (field, per_second) in [(NanoOfDay, 1_000_000_000), (MilliOfDay, 1000)] {
        let Some(n) = fields.take(field) else { continue };
        within(Some(n), 0, civil::DAY * per_second - 1)?;
        let (second, rest) = (n / per_second, n % per_second);
        let scale = 1_000_000_000 / per_second;
        // Nanoseconds that go beyond what this field tells may stay.
        let nano = fields.get(Nano).filter(|nano| nano / scale == rest).unwrap_or(rest * scale);
        let parts = [(Hour, second / 3600), (Minute, second / 60 % 60), (Second, second % 60), (Nano, nano)];
        for (field, value) in parts {
            matches(fields.set(field, value))?;
        }
    }
    within(fields.get(Hour), 0, 23)?;
    within(fields.get(Minute), 0, 59)?;
    within(fields.get(Second), 0, 59)?;
    within(fields.get(Nano), 0, LAST_NANO)?;
    if let Some(period) = fields.period {
        day_period_hour(fields, period)?;
    }
    let parts = [Hour, Minute, Second, Nano].map(|f| fields.get(f));
    let (hour, minute, second, nano) = match parts {
        [Some(h), None, None, None] => (h, 0, 0, 0),
        [Some(h), Some(m), None, None] => (h, m, 0, 0),
        [Some(h), Some(m), Some(s), nano] => (h, m, s, nano.unwrap_or(0)),
        _ => return Ok(None),
    };
    Ok(Some((hour * 3600 + minute * 60 + second, nano)))
}

/// A part of the day tells which half an hour is in. Without an hour it
/// says nothing, and neither does it if it fits none of the two halves.
fn day_period_hour(fields: &mut Fields, period: crate::names::DayPeriod) -> Resolved<()> {
    let minute = fields.get(Minute).unwrap_or(0);
    if let Some(hour) = fields.get(Hour) {
        return matches(period.includes(hour * 60 + minute));
    }
    if let Some(hour) = fields.get(HalfDayHour) {
        let hour = if period.includes((hour + 12) * 60 + minute) { hour + 12 } else { hour };
        return matches(fields.set(Hour, hour));
    }
    Ok(())
}

/// The year, if it is given as one of an era. Without an era it is not
/// certain which year is meant, though it has to agree with one that is
/// given as well.
fn year_of_era(fields: &mut Fields) -> Resolved<()> {
    within(fields.get(Era), 0, 1)?;
    let Some(year) = fields.get(YearOfEra) else { return Ok(()) };
    within(Some(year), 1, MAX_YEAR)?;
    let common = match (fields.get(Era), fields.get(Year)) {
        (Some(era), _) => era == 1,
        (None, Some(year)) => year > 0,
        (None, None) => return Ok(()),
    };
    matches(fields.set(Year, if common { year } else { 1 - year }))
}

/// The date, if the fields give it without doubt.
fn stated_date(fields: &mut Fields, weeks: WeekRule) -> Resolved<Option<i64>> {
    if let Some(day) = fields.take(LocalWeekday) {
        within(Some(day), 1, 7)?;
        matches(fields.set(Weekday, (day + weeks.first_day - 2) % 7 + 1))?;
    }
    if let Some(day) = fields.get(JulianDay) {
        within(Some(day), -MAX_YEAR * 366, MAX_YEAR * 366)?;
        return Ok(Some(day - 40_587));
    }
    let Some(year) = fields.get(Year) else { return week_date(fields, weeks) };
    let given = |field| fields.get(field);
    if let (Some(month), Some(day)) = (given(Month), given(Day)) {
        return date(year, month, day).map(Some).map_err(|_| Refusal::Mismatch);
    }
    if let (Some(month), Some(weekday)) = (given(Month), given(Weekday)) {
        within(Some(year), -MAX_YEAR, MAX_YEAR)?;
        within(Some(month), 1, 12)?;
        let first = civil::days(year, month, 1);
        let day = if let Some(week) = given(AlignedWeek) {
            within(Some(week), 1, 5)?;
            Some(first + (week - 1) * 7 + (weekday - civil::weekday(first)).rem_euclid(7))
        } else if let Some(week) = given(WeekOfMonth) {
            within(Some(week), 0, 6)?;
            let start = weeks.week_start(first) + (week - weeks.week_of_month(first)) * 7;
            Some(start + (weekday - weeks.first_day).rem_euclid(7))
        } else {
            None
        };
        if let Some(day) = day {
            matches(civil::date(day).month == month)?;
            return Ok(Some(day));
        }
    }
    if let Some(day) = given(DayOfYear) {
        return year_day(year, day).map(Some).map_err(|_| Refusal::Mismatch);
    }
    week_date(fields, weeks)
}

/// The date of a week and its day.
fn week_date(fields: &mut Fields, weeks: WeekRule) -> Resolved<Option<i64>> {
    if !fields.has(Week) {
        return Ok(None);
    }
    let (Some(year), Some(week), Some(day)) = (fields.get(WeekYear), fields.get(Week), fields.get(Weekday))
    else {
        return Ok(None);
    };
    within(Some(year), -MAX_YEAR, MAX_YEAR)?;
    within(Some(week), 1, 53)?;
    let date = weeks.year_start(year) + (week - 1) * 7 + (day - weeks.first_day).rem_euclid(7);
    matches(weeks.week_of(date).0 == year)?;
    Ok(Some(date))
}

/// Whether what else is known about a date is true for it.
fn check_date(fields: &Fields, days: i64, weeks: WeekRule) -> Resolved<()> {
    let agrees = |field: Field| {
        let Some(known) = fields.get(field) else { return true };
        date_field(days, field, weeks) == Some(known)
    };
    let all = [
        Era,
        YearOfEra,
        Year,
        Quarter,
        Month,
        Day,
        DayOfYear,
        JulianDay,
        AlignedWeek,
        WeekYear,
        Week,
        WeekOfMonth,
        Weekday,
        LocalWeekday,
    ];
    matches(all.into_iter().all(agrees))
}

fn check_time(fields: &Fields, second: i64) -> Resolved<()> {
    let hour = second / 3600;
    let agrees = |field: Field, value: i64| fields.get(field).is_none_or(|known| known == value);
    matches(agrees(HalfDay, hour / 12) && agrees(HalfDayHour, hour % 12))
}

/// What a field is on a day, or `None` for a field of the time.
pub(crate) fn date_field(days: i64, field: Field, weeks: WeekRule) -> Option<i64> {
    let Date { year, month, day } = civil::date(days);
    Some(match field {
        Era => i64::from(year > 0),
        YearOfEra => {
            if year > 0 {
                year
            } else {
                1 - year
            }
        }
        Year => year,
        Quarter => (month + 2) / 3,
        Month => month,
        Day => day,
        DayOfYear => civil::day_of_year(days),
        JulianDay => days + 40_587,
        AlignedWeek => (day - 1) / 7 + 1,
        WeekYear => weeks.week_of(days).0,
        Week => weeks.week_of(days).1,
        WeekOfMonth => weeks.week_of_month(days),
        Weekday => civil::weekday(days),
        LocalWeekday => weeks.local_weekday(days),
        _ => return None,
    })
}

/// The first date the fields can mean, when they leave it open. With only
/// a time, it is the first of all.
fn likely_date(fields: &Fields, weeks: WeekRule, has_time: bool) -> Resolved<i64> {
    let given = |field| fields.get(field);
    if let Some(year) = given(WeekYear) {
        within(Some(year), i32::MIN.into(), i32::MAX.into())?;
        let first = if weeks.first_day == 7 { "SUNDAY" } else { "MONDAY" };
        let rule = format!("[WeekFields[{first},{}]]", weeks.min_days);
        if !(-MAX_YEAR..=MAX_YEAR).contains(&year) {
            return Err(invalid_year(&format!("WeekBasedYear{rule}"), year));
        }
        let week = given(Week).unwrap_or(1);
        if !(1..=53).contains(&week) {
            let range = if (0..=54).contains(&week) { "1 - 52/53" } else { "0/1 - 52/54" };
            let text = format!("Invalid value for WeekOfWeekBasedYear{rule} (valid values {range}): {week}");
            return Err(Refusal::Invalid(text));
        }
        let day = given(Weekday).filter(|_| fields.has(Week)).unwrap_or(weeks.first_day);
        return Ok(weeks.year_start(year) + (week - 1) * 7 + (day - weeks.first_day).rem_euclid(7));
    }
    let year = given(Year).or(given(YearOfEra));
    if let (Some(year), Some(day)) = (year, given(DayOfYear))
        && !(fields.has(Month) && fields.has(Day))
    {
        return year_day(year, day);
    }
    if let Some(month) = given(Month) {
        return date(year.unwrap_or(1970), month, given(Day).unwrap_or(1));
    }
    match year {
        None if !has_time => Err(Refusal::Mismatch),
        Some(year) if !has_time => date(year, 1, 1),
        _ if fields.has(Year) && fields.has(Weekday) => {
            Err(Refusal::Invalid("Unsupported field: DayOfYear".to_owned()))
        }
        _ => Ok(0),
    }
}

fn invalid_year(field: &str, year: i64) -> Refusal {
    Refusal::Invalid(format!("Invalid value for {field} (valid values -{MAX_YEAR} - {MAX_YEAR}): {year}"))
}

pub(crate) fn date(year: i64, month: i64, day: i64) -> Resolved<i64> {
    let invalid = |text: String| Err(Refusal::Invalid(text));
    if !(-MAX_YEAR..=MAX_YEAR).contains(&year) {
        return Err(invalid_year("Year", year));
    }
    if !(1..=12).contains(&month) {
        return invalid(format!("Invalid value for MonthOfYear (valid values 1 - 12): {month}"));
    }
    if !(1..=31).contains(&day) {
        return invalid(format!("Invalid value for DayOfMonth (valid values 1 - 28/31): {day}"));
    }
    if day > civil::month_length(year, month) {
        if (month, day) == (2, 29) {
            return invalid(format!("Invalid date 'February 29' as '{year}' is not a leap year"));
        }
        let names = ["FEBRUARY", "APRIL", "JUNE", "SEPTEMBER", "NOVEMBER"];
        let name = names[[2, 4, 6, 9, 11].iter().position(|&m| m == month).unwrap_or(0)];
        return invalid(format!("Invalid date '{name} {day}'"));
    }
    Ok(civil::days(year, month, day))
}

fn year_day(year: i64, day: i64) -> Resolved<i64> {
    let first = date(year, 1, 1)?;
    if !(1..=366).contains(&day) {
        let text = format!("Invalid value for DayOfYear (valid values 1 - 365/366): {day}");
        return Err(Refusal::Invalid(text));
    }
    if day == 366 && !civil::is_leap(year) {
        let text = format!("Invalid date 'DayOfYear 366' as '{year}' is not a leap year");
        return Err(Refusal::Invalid(text));
    }
    Ok(first + day - 1)
}

/// The rule the letters `Y`, `w`, `W` and `e` follow in custom patterns.
pub(crate) const PATTERN_WEEKS: WeekRule = SUNDAY_WEEKS;
