//! Calendar arithmetic on days since 1970-01-01, in the Gregorian calendar
//! extended to all years.

pub const DAY: i64 = 86_400;

/// Years beyond this are refused everywhere, which keeps the arithmetic
/// far from overflowing.
pub const MAX_YEAR: i64 = 999_999_999;

/// The first day of the year `-MAX_YEAR` and the last one of `MAX_YEAR`,
/// counted from 1970.
pub const FIRST_DAY: i64 = -365_243_219_162;
pub const LAST_DAY: i64 = 365_241_780_471;

/// Days in 400 years, after which the calendar repeats.
pub const ERA_DAYS: i64 = 146_097;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Date {
    pub year: i64,
    pub month: i64,
    pub day: i64,
}

/// Which day starts a week, and how many days of a new year the first
/// week needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WeekRule {
    pub first_day: i64,
    pub min_days: i64,
}

pub const ISO_WEEKS: WeekRule = WeekRule { first_day: 1, min_days: 4 };
/// What the letters `Y`, `w`, `W` and `e` of a custom pattern mean.
pub const SUNDAY_WEEKS: WeekRule = WeekRule { first_day: 7, min_days: 1 };

/// Years are counted from March, so that the leap day is the last one.
pub fn days(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * ERA_DAYS + day_of_era - 719_468
}

/// The same for years from 0 to 9999, with cheaper divisions.
#[inline]
pub fn days_of_common_era(year: u32, month: u32, day: u32) -> i32 {
    // Counted from March of the year -400, to stay above 0.
    let (y, m) = if month <= 2 { (year + 399, month + 9) } else { (year + 400, month - 3) };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day;
    days as i32 - 865_566
}

pub fn date(days: i64) -> Date {
    let z = days + 719_468;
    let era = z.div_euclid(ERA_DAYS);
    let day_of_era = z.rem_euclid(ERA_DAYS);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let m = (5 * day_of_year + 2) / 153;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    Date { year, month, day: day_of_year - (153 * m + 2) / 5 + 1 }
}

pub fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

pub fn month_length(year: i64, month: i64) -> i64 {
    match month {
        2 => 28 + i64::from(is_leap(year)),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Monday is 1, Sunday is 7.
pub fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7) + 1
}

pub fn day_of_year(days: i64) -> i64 {
    days - self::days(date(days).year, 1, 1) + 1
}

impl WeekRule {
    /// The first day of the first week of `year`.
    pub fn year_start(self, year: i64) -> i64 {
        self.first_week(days(year, 1, 1))
    }

    /// The first day of the first full enough week of the year or month
    /// that starts at `first`.
    fn first_week(self, first: i64) -> i64 {
        let week = self.week_start(first);
        if 7 - (first - week) >= self.min_days { week } else { week + 7 }
    }

    pub fn week_start(self, days: i64) -> i64 {
        days - (weekday(days) - self.first_day).rem_euclid(7)
    }

    /// The year a week belongs to, and its number in that year.
    pub fn week_of(self, days: i64) -> (i64, i64) {
        let year = date(days).year;
        let year = (year - 1..=year + 1).rev().find(|&y| self.year_start(y) <= days).unwrap_or(year);
        (year, (days - self.year_start(year)) / 7 + 1)
    }

    /// Days of a month before its first week are in week 0.
    pub fn week_of_month(self, days: i64) -> i64 {
        let first = days - date(days).day + 1;
        (days - self.first_week(first)).div_euclid(7) + 1
    }

    /// 1 for the day a week starts with.
    pub fn local_weekday(self, days: i64) -> i64 {
        (weekday(days) - self.first_day).rem_euclid(7) + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calendar_ends_where_it_should() {
        assert_eq!(days(-MAX_YEAR, 1, 1), FIRST_DAY);
        assert_eq!(days(MAX_YEAR, 12, 31), LAST_DAY);
    }

    #[test]
    fn days_and_dates_convert_both_ways() {
        assert_eq!(days(1970, 1, 1), 0);
        assert_eq!(days(2024, 2, 29), 19_782);
        for d in (-1_000_000..1_000_000).step_by(37).chain([-365_000_000_000, 365_000_000_000]) {
            let Date { year, month, day } = date(d);
            assert_eq!(days(year, month, day), d);
            assert!((1..=month_length(year, month)).contains(&day));
            if (0..=9999).contains(&year) {
                assert_eq!(i64::from(days_of_common_era(year as u32, month as u32, day as u32)), d);
            }
        }
    }

    #[test]
    fn weeks_are_counted_from_the_day_their_rule_says() {
        let d = days(2021, 1, 3);
        assert_eq!(weekday(d), 7);
        assert_eq!(ISO_WEEKS.week_of(d), (2020, 53));
        assert_eq!(SUNDAY_WEEKS.week_of(d), (2021, 2));
        assert_eq!(SUNDAY_WEEKS.week_of(days(2023, 12, 31)), (2024, 1));
        assert_eq!(ISO_WEEKS.year_start(2024), days(2024, 1, 1));
    }
}
