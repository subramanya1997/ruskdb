//! Date math: `now-1d/d`, `2024-01-01||+1M/M`.

use crate::civil::{self, DAY, Date, FIRST_DAY, LAST_DAY, MAX_YEAR};
use crate::zone::TimeZone;
use crate::{DateError, DateFormat, epoch};

impl DateFormat {
    /// The moment an expression stands for: a date, or `now` or a date and
    /// `||` with what is to be added to it or rounded. Days and what is
    /// longer begin in `zone`, or else in UTC.
    ///
    /// With `round_up` it is the last moment the expression can mean, up to
    /// its millisecond, and otherwise the first. Of the ends of a range,
    /// `gt` and `lte` need the last, `gte` and `lt` the first.
    pub fn date_math(
        &self,
        expression: &str,
        now: i128,
        zone: Option<&TimeZone>,
        round_up: bool,
    ) -> Result<i128, DateError> {
        let (start, math) = if let Some(math) = expression.strip_prefix("now") {
            (now, math)
        } else if let Some((date, math)) = expression.split_once("||") {
            (self.date_in_math(date, zone, false)?, math)
        } else {
            return self.date_in_math(expression, zone, round_up);
        };
        if math.is_empty() {
            return Ok(start);
        }
        let zone = zone.unwrap_or(const { &TimeZone::UTC });
        apply(math, start, zone, round_up)
    }

    fn date_in_math(&self, date: &str, zone: Option<&TimeZone>, round_up: bool) -> Result<i128, DateError> {
        self.read(date, zone, round_up).map_err(|error| {
            if date.is_empty() {
                return error;
            }
            let pattern = self.pattern();
            DateError::new(format!("failed to parse date field [{date}] with format [{pattern}]: [{error}]"))
        })
    }
}

fn apply(math: &str, start: i128, zone: &TimeZone, round_up: bool) -> Result<i128, DateError> {
    let error = |text: &str| Err(DateError::new(format!("{text} date math [{math}]")));
    let Some(mut moment) = Moment::new(start, zone) else {
        return Err(DateError::new("the date is out of range"));
    };
    let mut rest = math.chars();
    while let Some(operator) = rest.next() {
        if !matches!(operator, '+' | '-' | '/') {
            return error("operator not supported for");
        }
        let digits = rest.as_str();
        let count = digits.bytes().take_while(u8::is_ascii_digit).count();
        let number = match &digits[..count] {
            "" => 1,
            // Without a unit after it the number does not matter.
            _ if count == digits.len() => return error("truncated"),
            digits => match digits.parse::<i32>() {
                Ok(number) => i64::from(number),
                Err(_) => return error("invalid number in"),
            },
        };
        if operator == '/' && number != 1 {
            let text = format!("rounding `/` can only be used on single unit types [{math}]");
            return Err(DateError::new(text));
        }
        rest = digits[count..].chars();
        let Some(letter) = rest.next() else { return error("truncated") };
        let Some(unit) = Unit::of(letter) else {
            return error(&format!("unit [{letter}] not supported for"));
        };
        match operator {
            '+' => moment.add(unit, number)?,
            '-' => moment.add(unit, -number)?,
            _ => {
                moment.round(unit);
                if round_up {
                    moment.add(unit, 1)?;
                    moment.back_one_milli();
                }
            }
        }
    }
    Ok(moment.nanos())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Year,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
}

impl Unit {
    fn of(letter: char) -> Option<Unit> {
        Some(match letter {
            'y' => Unit::Year,
            'M' => Unit::Month,
            'w' => Unit::Week,
            'd' => Unit::Day,
            'h' | 'H' => Unit::Hour,
            'm' => Unit::Minute,
            's' => Unit::Second,
            _ => return None,
        })
    }
}

/// A moment in a time zone.
struct Moment<'a> {
    seconds: i64,
    nano: i64,
    offset: i32,
    zone: &'a TimeZone,
}

impl<'a> Moment<'a> {
    fn new(nanos: i128, zone: &'a TimeZone) -> Option<Moment<'a>> {
        let (seconds, nano) = epoch::split(nanos)?;
        Some(Moment { seconds, nano, offset: zone.offset_at(seconds), zone })
    }

    fn nanos(&self) -> i128 {
        i128::from(self.seconds) * 1_000_000_000 + i128::from(self.nano)
    }

    /// The local day and second of the day.
    fn local(&self) -> (i64, i64) {
        let local = self.seconds + i64::from(self.offset);
        (local.div_euclid(DAY), local.rem_euclid(DAY))
    }

    /// Goes to a local time. If that occurs twice, the offset is kept.
    fn set_local(&mut self, days: i64, second: i64) {
        let local = days * DAY + second;
        self.set_seconds(self.zone.seconds_at(local, Some(self.offset)));
    }

    fn set_seconds(&mut self, seconds: i64) {
        self.seconds = seconds;
        self.offset = self.zone.offset_at(seconds);
    }

    /// Days and longer units keep the local time, the shorter ones are
    /// time that passes.
    fn add(&mut self, unit: Unit, number: i64) -> Result<(), DateError> {
        let (days, second) = self.local();
        let days = match unit {
            Unit::Year => add_months(days, number * 12)?,
            Unit::Month => add_months(days, number)?,
            Unit::Week => days + number * 7,
            Unit::Day => days + number,
            Unit::Hour => return self.add_seconds(number * 3600),
            Unit::Minute => return self.add_seconds(number * 60),
            Unit::Second => return self.add_seconds(number),
        };
        check_day(days)?;
        self.set_local(days, second);
        Ok(())
    }

    fn add_seconds(&mut self, number: i64) -> Result<(), DateError> {
        let seconds = self.seconds + number;
        check_day(seconds.div_euclid(DAY))?;
        self.set_seconds(seconds);
        Ok(())
    }

    /// Goes to the start of a unit.
    fn round(&mut self, unit: Unit) {
        let (days, second) = self.local();
        self.nano = 0;
        let (days, second) = match unit {
            Unit::Year => (civil::days(civil::date(days).year, 1, 1), 0),
            Unit::Month => (days + 1 - civil::date(days).day, 0),
            Unit::Week => (civil::ISO_WEEKS.week_start(days), 0),
            Unit::Day => (days, 0),
            Unit::Hour => (days, second - second % 3600),
            Unit::Minute => (days, second - second % 60),
            Unit::Second => (days, second),
        };
        self.set_local(days, second);
    }

    /// From the start of a unit to the last millisecond before it.
    fn back_one_milli(&mut self) {
        self.set_seconds(self.seconds - 1);
        self.nano = 999_000_000;
    }
}

/// The same day of another month, or the last one if that is shorter.
fn add_months(days: i64, number: i64) -> Result<i64, DateError> {
    let Date { year, month, day } = civil::date(days);
    let months = year * 12 + month - 1 + number;
    let (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
    if !(-MAX_YEAR..=MAX_YEAR).contains(&year) {
        let range = format!("-{MAX_YEAR} - {MAX_YEAR}");
        return Err(DateError::new(format!("Invalid value for Year (valid values {range}): {year}")));
    }
    Ok(civil::days(year, month, day.min(civil::month_length(year, month))))
}

fn check_day(days: i64) -> Result<(), DateError> {
    if (FIRST_DAY..=LAST_DAY).contains(&days) {
        return Ok(());
    }
    let range = format!("{FIRST_DAY} - {LAST_DAY}");
    Err(DateError::new(format!("Invalid value for EpochDay (valid values {range}): {days}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i128 = 1_000_000_000;

    fn math(expression: &str, zone: Option<&str>, round_up: bool) -> Result<i128, String> {
        let format = DateFormat::parse_pattern("strict_date_optional_time||epoch_millis").unwrap();
        let zone = zone.map(|id| TimeZone::parse(id).unwrap());
        // 2024-02-03T04:05:06.789Z
        let now = 1_706_933_106_789_000_000;
        format.date_math(expression, now, zone.as_ref(), round_up).map_err(|e| e.to_string())
    }

    #[test]
    fn now_is_the_moment_given() {
        assert_eq!(math("now", None, true), Ok(1_706_933_106_789_000_000));
        assert_eq!(math("now/d", None, false), Ok(1_706_918_400 * SECOND));
        assert_eq!(math("now/d", None, true), Ok(1_707_004_800 * SECOND - 1_000_000));
        // In Berlin the day began an hour earlier.
        assert_eq!(math("now/d", Some("Europe/Berlin"), false), Ok(1_706_914_800 * SECOND));
    }

    #[test]
    fn what_cannot_be_understood_is_an_error() {
        let error = |expression| math(expression, None, false).unwrap_err();
        assert_eq!(error("now+1"), "truncated date math [+1]");
        assert_eq!(error("now+1x"), "unit [x] not supported for date math [+1x]");
        assert_eq!(error("now/2d"), "rounding `/` can only be used on single unit types [/2d]");
        assert_eq!(error("now+99999999999d"), "invalid number in date math [+99999999999d]");
        assert_eq!(error("nowhere"), "operator not supported for date math [here]");
        assert_eq!(error("||+1d"), "cannot parse empty datetime");
    }
}
