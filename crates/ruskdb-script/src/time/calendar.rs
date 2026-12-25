//! Dates and times of day as `java.time` counts them: the ISO calendar over
//! years -999,999,999 to 999,999,999.

use crate::error::{Result, date_time};

pub(crate) const MAX_YEAR: i32 = 999_999_999;
pub(crate) const DAY_NANOS: i64 = 86_400_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Date {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

/// Nanoseconds since midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Time(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DateTime {
    pub date: Date,
    pub time: Time,
}

/// Seconds since 1970 and the nanoseconds after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Instant {
    pub seconds: i64,
    pub nanos: u32,
}

pub(crate) const MONTHS: [&str; 12] = [
    "JANUARY",
    "FEBRUARY",
    "MARCH",
    "APRIL",
    "MAY",
    "JUNE",
    "JULY",
    "AUGUST",
    "SEPTEMBER",
    "OCTOBER",
    "NOVEMBER",
    "DECEMBER",
];

pub(crate) const WEEKDAYS: [&str; 7] =
    ["MONDAY", "TUESDAY", "WEDNESDAY", "THURSDAY", "FRIDAY", "SATURDAY", "SUNDAY"];

/// `MONDAY` as `Monday`.
pub(crate) fn capitalized(name: &str) -> String {
    let (first, rest) = name.split_at(1);
    format!("{first}{}", rest.to_ascii_lowercase())
}

pub(crate) fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

pub(crate) fn month_length(year: i64, month: u8) -> u8 {
    match month {
        2 => 28 + u8::from(is_leap(year)),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Fails as Java does when a field is out of its range.
pub(crate) fn within(name: &str, value: i64, low: i64, high: i64) -> Result<i64> {
    if (low..=high).contains(&value) {
        return Ok(value);
    }
    Err(date_time(format!(
        "Invalid value for {name} (valid values {low} - {}): {value}",
        highest(name, high)
    )))
}

/// The upper end of a field, which is not always the same: `28/31`.
pub(crate) fn highest(name: &str, high: i64) -> String {
    let least = match name {
        "DayOfMonth" => 28,
        "DayOfYear" => 365,
        "DayOfQuarter" => 90,
        "AlignedWeekOfMonth" => 4,
        "WeekOfWeekBasedYear" => 52,
        "YearOfEra" => 999_999_999,
        _ => return high.to_string(),
    };
    format!("{least}/{high}")
}

impl Date {
    pub fn new(year: i64, month: i64, day: i64) -> Result<Date> {
        within("Year", year, -(MAX_YEAR as i64), MAX_YEAR as i64)?;
        within("MonthOfYear", month, 1, 12)?;
        within("DayOfMonth", day, 1, 31)?;
        let month = month as u8;
        if day > month_length(year, month) as i64 {
            let name = MONTHS[month as usize - 1];
            return Err(date_time(match day {
                29 => format!("Invalid date 'February 29' as '{year}' is not a leap year"),
                _ => format!("Invalid date '{name} {day}'"),
            }));
        }
        Ok(Date { year: year as i32, month, day: day as u8 })
    }

    /// The date in a month, or the last day of the month if that is earlier.
    fn clamped(year: i64, month: u8, day: u8) -> Result<Date> {
        within("Year", year, -(MAX_YEAR as i64), MAX_YEAR as i64)?;
        Ok(Date { year: year as i32, month, day: day.min(month_length(year, month)) })
    }

    /// Days since 1970, by counting years from March so that the leap day
    /// comes last.
    pub fn epoch_day(self) -> i64 {
        let month = self.month as i64;
        let year = self.year as i64 - i64::from(month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + self.day as i64 - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    pub fn from_epoch_day(day: i64) -> Result<Date> {
        within("EpochDay", day, -365_243_219_162, 365_241_780_471)?;
        let day = day + 719_468;
        let era = day.div_euclid(146_097);
        let day_of_era = day.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted = (5 * day_of_year + 2) / 153;
        let month = (shifted + 2) % 12 + 1;
        let year = year_of_era + era * 400 + i64::from(month <= 2);
        Ok(Date {
            year: year as i32,
            month: month as u8,
            day: (day_of_year - (153 * shifted + 2) / 5 + 1) as u8,
        })
    }

    pub fn from_year_day(year: i64, day: i64) -> Result<Date> {
        within("Year", year, -(MAX_YEAR as i64), MAX_YEAR as i64)?;
        within("DayOfYear", day, 1, 366)?;
        if day == 366 && !is_leap(year) {
            return Err(date_time(format!("Invalid date 'DayOfYear 366' as '{year}' is not a leap year")));
        }
        Date::from_epoch_day(Date { year: year as i32, month: 1, day: 1 }.epoch_day() + day - 1)
    }

    /// 1 for Monday to 7 for Sunday.
    pub fn weekday(self) -> i64 {
        (self.epoch_day() + 3).rem_euclid(7) + 1
    }

    pub fn day_of_year(self) -> i64 {
        self.epoch_day() - Date { year: self.year, month: 1, day: 1 }.epoch_day() + 1
    }

    pub fn is_leap(self) -> bool {
        is_leap(self.year as i64)
    }

    pub fn length_of_month(self) -> i64 {
        month_length(self.year as i64, self.month) as i64
    }

    /// Year and number of the ISO week.
    pub fn week(self) -> (i64, i64) {
        let thursday = self.epoch_day() - self.weekday() + 4;
        let year = Date::from_epoch_day(thursday).map_or(self.year, |d| d.year);
        let first = Date { year, month: 1, day: 1 }.epoch_day();
        (year as i64, (thursday - first) / 7 + 1)
    }

    pub fn proleptic_month(self) -> i64 {
        self.year as i64 * 12 + self.month as i64 - 1
    }

    pub fn plus_days(self, days: i64) -> Result<Date> {
        let day = self.epoch_day().checked_add(days).ok_or_else(overflow)?;
        Date::from_epoch_day(day)
    }

    pub fn plus_months(self, months: i64) -> Result<Date> {
        let month = self.proleptic_month().checked_add(months).ok_or_else(overflow)?;
        Date::clamped(month.div_euclid(12), (month.rem_euclid(12) + 1) as u8, self.day)
    }

    /// Whole months from this date to another.
    pub fn months_until(self, end: Date) -> i64 {
        let packed = |d: Date| d.proleptic_month() * 32 + d.day as i64;
        (packed(end) - packed(self)) / 32
    }
}

pub(crate) fn overflow() -> crate::error::Thrown {
    crate::error::arithmetic("long overflow")
}

impl Time {
    pub fn new(hour: i64, minute: i64, second: i64, nano: i64) -> Result<Time> {
        within("HourOfDay", hour, 0, 23)?;
        within("MinuteOfHour", minute, 0, 59)?;
        within("SecondOfMinute", second, 0, 59)?;
        within("NanoOfSecond", nano, 0, 999_999_999)?;
        Ok(Time((hour * 3600 + minute * 60 + second) * 1_000_000_000 + nano))
    }

    pub fn hour(self) -> i64 {
        self.0 / 3_600_000_000_000
    }

    pub fn minute(self) -> i64 {
        self.0 / 60_000_000_000 % 60
    }

    pub fn second(self) -> i64 {
        self.0 / 1_000_000_000 % 60
    }

    pub fn nano(self) -> i64 {
        self.0 % 1_000_000_000
    }

    /// `10:15`, `10:15:30` or with as many groups of digits as needed.
    pub fn show(self) -> String {
        let mut text = format!("{:02}:{:02}", self.hour(), self.minute());
        let (second, nano) = (self.second(), self.nano());
        if second > 0 || nano > 0 {
            text.push_str(&format!(":{second:02}"));
            text.push_str(&fraction(nano));
        }
        text
    }
}

/// `.123`, `.123456` or `.123456789`; nothing for zero.
pub(crate) fn fraction(nano: i64) -> String {
    if nano == 0 {
        String::new()
    } else if nano % 1_000_000 == 0 {
        format!(".{:03}", nano / 1_000_000)
    } else if nano % 1_000 == 0 {
        format!(".{:06}", nano / 1_000)
    } else {
        format!(".{nano:09}")
    }
}

/// Years beyond four digits have a sign, as ISO wants it.
pub(crate) fn show_year(year: i32) -> String {
    match year {
        0..=9999 => format!("{year:04}"),
        10_000.. => format!("+{year}"),
        _ => format!("-{:04}", -(year as i64)),
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{:02}-{:02}", show_year(self.year), self.month, self.day)
    }
}

impl std::fmt::Display for DateTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}T{}", self.date, self.time.show())
    }
}

impl DateTime {
    /// Seconds since 1970 if this were UTC.
    pub fn seconds(self) -> i64 {
        self.date.epoch_day() * 86_400 + self.time.0 / 1_000_000_000
    }

    pub fn from_seconds(seconds: i64, nanos: u32) -> Result<DateTime> {
        let date = Date::from_epoch_day(seconds.div_euclid(86_400))?;
        let time = Time(seconds.rem_euclid(86_400) * 1_000_000_000 + nanos as i64);
        Ok(DateTime { date, time })
    }

    /// Adds nanoseconds, which may be more than an `i64` of them.
    pub fn plus_nanos(self, nanos: i128) -> Result<DateTime> {
        let total = self.time.0 as i128 + nanos;
        let days = i64::try_from(total.div_euclid(DAY_NANOS as i128)).map_err(|_| overflow())?;
        Ok(DateTime {
            date: self.date.plus_days(days)?,
            time: Time(total.rem_euclid(DAY_NANOS as i128) as i64),
        })
    }

    pub fn nanos(self) -> i128 {
        self.date.epoch_day() as i128 * DAY_NANOS as i128 + self.time.0 as i128
    }
}

impl Instant {
    pub const MIN: i64 = -31_557_014_167_219_200;
    pub const MAX: i64 = 31_556_889_864_403_199;

    pub fn new(seconds: i64, nanos: i64) -> Result<Instant> {
        let seconds = seconds.checked_add(nanos.div_euclid(1_000_000_000)).ok_or_else(overflow)?;
        if !(Self::MIN..=Self::MAX).contains(&seconds) {
            return Err(date_time("Instant exceeds minimum or maximum instant"));
        }
        Ok(Instant { seconds, nanos: nanos.rem_euclid(1_000_000_000) as u32 })
    }

    pub fn from_millis(millis: i64) -> Instant {
        Instant { seconds: millis.div_euclid(1000), nanos: millis.rem_euclid(1000) as u32 * 1_000_000 }
    }

    /// Nanoseconds since 1970, as `date_nanos` fields keep them.
    pub fn from_nanos(nanos: i64) -> Instant {
        Instant { seconds: nanos.div_euclid(1_000_000_000), nanos: nanos.rem_euclid(1_000_000_000) as u32 }
    }

    pub fn millis(self) -> Result<i64> {
        self.seconds
            .checked_mul(1000)
            .and_then(|ms| ms.checked_add(self.nanos as i64 / 1_000_000))
            .ok_or_else(overflow)
    }

    pub fn nanos(self) -> i128 {
        self.seconds as i128 * 1_000_000_000 + self.nanos as i128
    }

    pub fn plus_nanos(self, nanos: i128) -> Result<Instant> {
        let total = self.nanos() + nanos;
        let seconds = i64::try_from(total.div_euclid(1_000_000_000)).map_err(|_| overflow())?;
        Instant::new(seconds, total.rem_euclid(1_000_000_000) as i64)
    }

    pub fn show(self) -> String {
        let Ok(utc) = DateTime::from_seconds(self.seconds, 0) else { return String::new() };
        let t = utc.time;
        let nanos = fraction(self.nanos as i64);
        format!("{}T{:02}:{:02}:{:02}{nanos}Z", utc.date, t.hour(), t.minute(), t.second())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_dates_go_both_ways() {
        for day in
            [-719_529, -719_528, -1, 0, 59, 11_016, 19_782, 2_932_896, 365_241_780_471, -365_243_219_162]
        {
            assert_eq!(Date::from_epoch_day(day).unwrap().epoch_day(), day);
        }
        assert_eq!(Date::from_epoch_day(19_782).unwrap().to_string(), "2024-02-29");
        assert_eq!(Date::from_epoch_day(-719_528).unwrap().to_string(), "0000-01-01");
    }

    #[test]
    fn weeks_belong_to_the_year_of_their_thursday() {
        assert_eq!(Date::new(2021, 1, 3).unwrap().week(), (2020, 53));
        assert_eq!(Date::new(2024, 12, 30).unwrap().week(), (2025, 1));
        assert_eq!(Date::new(2024, 2, 29).unwrap().weekday(), 4);
    }

    #[test]
    fn months_end_early() {
        let date = Date::new(2024, 1, 31).unwrap();
        assert_eq!(date.plus_months(1).unwrap().to_string(), "2024-02-29");
        assert_eq!(date.plus_months(-2).unwrap().to_string(), "2023-11-30");
        assert!(Date::new(2023, 2, 29).is_err());
    }
}
