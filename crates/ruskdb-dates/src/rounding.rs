//! The buckets of a date histogram.

use crate::DateError;
use crate::civil::{self, DAY, Date};
use crate::zone::TimeZone;

const DAY_MILLIS: i64 = DAY * 1000;

/// Moments beyond this, 290 million years from now, are taken for this one,
/// so that no sum with an offset or a few months can overflow.
const LAST: i64 = i64::MAX - 10_000 * DAY_MILLIS;

/// How long buckets are, before a time zone changes that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interval {
    /// Milliseconds.
    Fixed(i64),
    /// The same for a second, minute or hour of the calendar, for which a
    /// change of the time zone within one is handled differently.
    Clock(i64),
    Day,
    /// From Monday.
    Week,
    /// Of the calendar, counted from January.
    Months(i64),
}

impl Interval {
    /// A `calendar_interval`, such as `1M` or `month`.
    pub fn calendar(text: &str) -> Result<Interval, DateError> {
        Ok(match text {
            "1s" | "second" => Interval::Clock(1000),
            "1m" | "minute" => Interval::Clock(60_000),
            "1h" | "hour" => Interval::Clock(3_600_000),
            "1d" | "day" => Interval::Day,
            "1w" | "week" => Interval::Week,
            "1M" | "month" => Interval::Months(1),
            "1q" | "quarter" => Interval::Months(3),
            "1y" | "year" => Interval::Months(12),
            _ => {
                let reason = "could not be parsed as a calendar interval.";
                return Err(DateError::new(format!("The supplied interval [{text}] {reason}")));
            }
        })
    }

    /// A `fixed_interval`, such as `30s` or `2d`.
    pub fn fixed(text: &str) -> Result<Interval, DateError> {
        in_millis(text, "date_histogram.fixedInterval").map(Interval::Fixed)
    }

    /// The first moment of the interval a local time is in, both as if the
    /// time were in UTC.
    #[inline]
    fn floor(self, millis: i64) -> i64 {
        match self {
            Interval::Fixed(length) | Interval::Clock(length) => {
                millis.saturating_sub(millis.rem_euclid(length))
            }
            Interval::Day => millis.div_euclid(DAY_MILLIS) * DAY_MILLIS,
            Interval::Week => civil::ISO_WEEKS.week_start(millis.div_euclid(DAY_MILLIS)) * DAY_MILLIS,
            Interval::Months(count) => {
                let days = millis.div_euclid(DAY_MILLIS);
                let Date { year, month, day } = civil::date(days);
                let first = month - (month - 1) % count;
                let start = if first == month { days - day + 1 } else { civil::days(year, first, 1) };
                start * DAY_MILLIS
            }
        }
    }

    /// Whether it is counted in time that passes rather than in days.
    fn is_time(self) -> bool {
        matches!(self, Interval::Fixed(_) | Interval::Clock(_))
    }

    /// The start of the interval after the one that begins at `start`.
    fn after(self, start: i64) -> i64 {
        match self {
            Interval::Fixed(length) | Interval::Clock(length) => start.saturating_add(length),
            Interval::Day => start.saturating_add(DAY_MILLIS),
            Interval::Week => start.saturating_add(7 * DAY_MILLIS),
            // Longer than any month, quarter or year, and shorter than two.
            Interval::Months(count) => self.floor(start.saturating_add((31 * count + 1) * DAY_MILLIS)),
        }
    }
}

/// Assigns moments to buckets, both in milliseconds since the epoch.
#[derive(Debug, Clone)]
pub struct Rounding {
    interval: Interval,
    zone: TimeZone,
    offset: i64,
}

impl Rounding {
    /// Buckets that begin in `zone`, moved by `offset` milliseconds.
    pub fn new(interval: Interval, zone: TimeZone, offset: i64) -> Result<Rounding, DateError> {
        if matches!(interval, Interval::Fixed(..1)) {
            return Err(DateError::new("Zero or negative time interval not supported"));
        }
        Ok(Rounding { interval, zone, offset })
    }

    /// The same buckets where they were not moved, and how far they were.
    pub fn split_offset(&self) -> (Rounding, i64) {
        (Rounding { offset: 0, ..self.clone() }, self.offset)
    }

    /// How long every bucket is, if they are all the same.
    pub fn even(&self) -> Option<i64> {
        match self.interval {
            Interval::Fixed(length) | Interval::Clock(length) => Some(length),
            Interval::Day => Some(DAY_MILLIS),
            Interval::Week => Some(7 * DAY_MILLIS),
            Interval::Months(_) => None,
        }
        .filter(|_| self.zone.is_fixed())
    }

    /// The start of the bucket that `millis` is in.
    #[inline]
    pub fn round(&self, millis: i64) -> i64 {
        self.start(millis.saturating_sub(self.offset)).saturating_add(self.offset)
    }

    /// The start of the bucket after the one that begins at `start`, or
    /// `i64::MAX` at the end of time.
    pub fn next(&self, start: i64) -> i64 {
        let start = start.saturating_sub(self.offset);
        let next = if let Interval::Fixed(length) | Interval::Clock(length) = self.interval {
            self.after(start, length)
        } else {
            let offset = i64::from(self.zone.offset_at(start.div_euclid(1000))) * 1000;
            let local = self.interval.after(self.interval.floor(start.saturating_add(offset)));
            self.first(local, start.saturating_add(800 * DAY_MILLIS))
        };
        next.saturating_add(self.offset)
    }

    /// The start of the bucket after the one at `start` that is `length` long,
    /// or longer or shorter if the clock was changed in it.
    fn after(&self, start: i64, length: i64) -> i64 {
        let mut millis = start;
        while millis < LAST {
            millis = millis.saturating_add(length);
            let next = self.start(millis);
            if next <= start {
                continue;
            }
            // Around a change of the clock there may be one more before it.
            let period = self.zone.period_at(next.div_euclid(1000));
            let changed = period.change.map_or(next, |change| change.at * 1000);
            let near = [changed - 1, changed].map(|millis| self.start(millis));
            return near.into_iter().filter(|&near| near > start).fold(next, i64::min);
        }
        i64::MAX
    }

    #[inline]
    fn start(&self, millis: i64) -> i64 {
        let millis = millis.clamp(-LAST, LAST);
        let period = self.zone.period_at(millis.div_euclid(1000));
        let offset = i64::from(period.offset) * 1000;
        let local = self.interval.floor(millis.saturating_add(offset));
        let start = local.saturating_sub(offset);
        let Some(change) = period.change else { return start };
        // The change set the clock from `old` to `new`.
        let changed = change.at * 1000;
        let (old, new) = (changed + i64::from(change.offset_before) * 1000, changed + offset);
        if start >= changed && (local >= old || self.interval.is_time()) {
            return start;
        }
        match self.interval {
            // The clock went back by a whole bucket or more.
            Interval::Clock(length) if old - new >= length => start,
            Interval::Clock(_) => self.start(start),
            // The time to start at was skipped.
            _ if local >= old => changed,
            // A long bucket may have seen many changes. Only what was near
            // its start matters.
            Interval::Fixed(_) if start < changed - 10 * DAY_MILLIS => self.start(start + 4 * DAY_MILLIS),
            Interval::Fixed(_) if old < new => self.start(local.saturating_sub(old - changed)),
            // The clock went back into a bucket that was over, so this
            // belongs to the one that was open.
            Interval::Fixed(_) => self.start(changed - 1),
            _ => self.first(local, changed),
        }
    }

    /// The first moment at which the clock shows `local`, or a later time
    /// if that was skipped. The moment is before `end`.
    #[cold]
    fn first(&self, local: i64, end: i64) -> i64 {
        let period = self.zone.period_at((end - 1).div_euclid(1000));
        let start = local.saturating_sub(i64::from(period.offset) * 1000);
        match period.change {
            Some(change) if local < (change.at + i64::from(change.offset_before)) * 1000 => {
                self.first(local, change.at * 1000)
            }
            Some(change) => start.max(change.at * 1000),
            None => start,
        }
    }
}

/// The `offset` of a date histogram in milliseconds: `+6h`, `-1d`, `90m`.
pub fn parse_offset(text: &str) -> Result<i64, DateError> {
    let (negative, length) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let millis = in_millis(length, "DateHistogramAggregationBuilder.parseOffset")?;
    Ok(if negative { millis.saturating_neg() } else { millis })
}

const NANOS_PER_MILLI: i128 = 1_000_000;

/// The same in milliseconds, of which only whole ones count.
fn in_millis(text: &str, setting: &str) -> Result<i64, DateError> {
    Ok(i64::try_from(duration(text, setting)? / NANOS_PER_MILLI).unwrap_or(i64::MAX))
}

/// Why a text is no length of time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotATime {
    Unit,
    Negative,
    /// The number, which would have to be a whole one.
    Fraction(String),
    /// What should be a number.
    Number(String),
}

/// A number and a unit of time in nanoseconds. Units may be in capitals, but
/// `M` is not `m`: elsewhere it stands for a month, and whoever wants to keep
/// something for `6M` does not mean six minutes. `-1`, alone or with a unit,
/// is let through, since it often stands for no limit.
pub fn time_in_nanos(text: &str) -> Result<i128, NotATime> {
    const UNITS: [(&str, i128); 7] = [
        ("nanos", 1),
        ("micros", 1000),
        ("ms", NANOS_PER_MILLI),
        ("s", 1000 * NANOS_PER_MILLI),
        ("m", 60_000 * NANOS_PER_MILLI),
        ("h", 3_600_000 * NANOS_PER_MILLI),
        ("d", DAY_MILLIS as i128 * NANOS_PER_MILLI),
    ];
    let blank = |c: char| c <= ' ';
    let lower = text.trim_matches(blank).to_ascii_lowercase();
    if lower == "-1" {
        return Ok(-NANOS_PER_MILLI);
    }
    if !lower.is_empty() && lower.bytes().all(|b| b == b'0') {
        return Ok(0);
    }
    // Elasticsearch takes no blank after an `m`, although it does after others.
    let is = |unit: &str| if unit == "m" { text.ends_with('m') } else { lower.ends_with(unit) };
    let (unit, nanos) = UNITS.iter().find(|(unit, _)| is(unit)).ok_or(NotATime::Unit)?;
    let number = lower[..lower.len() - unit.len()].trim_matches(blank);
    match number.parse::<i64>() {
        Ok(..-1) => Err(NotATime::Negative),
        Ok(number) => Ok(i128::from(number) * nanos),
        Err(_) if is_fractional(number) => Err(NotATime::Fraction(number.into())),
        Err(_) => Err(NotATime::Number(number.into())),
    }
}

impl NotATime {
    /// Says that `text` is wrong, which stands in `setting`.
    pub fn describe(&self, text: &str, setting: &str) -> String {
        let of_setting =
            |why| format!("failed to parse setting [{setting}] with value [{text}] as a time value: {why}");
        match self {
            Self::Unit => of_setting("unit is missing or unrecognized"),
            Self::Negative => of_setting("negative durations are not supported"),
            Self::Fraction(_) => {
                format!("failed to parse [{text}], fractional time values are not supported")
            }
            Self::Number(_) => format!("failed to parse [{text}]"),
        }
    }

    /// What was no number, if that is why.
    pub fn number(&self) -> Option<&str> {
        match self {
            Self::Unit | Self::Negative => None,
            Self::Fraction(number) | Self::Number(number) => Some(number),
        }
    }
}

/// The same, with an error that says so of `setting`.
pub fn duration(text: &str, setting: &str) -> Result<i128, DateError> {
    time_in_nanos(text).map_err(|why| DateError::new(why.describe(text, setting)))
}

/// Whether Java would read it as a floating point number: `1.5`, `1e3`, `2f`.
fn is_fractional(number: &str) -> bool {
    let number = number.strip_suffix(['f', 'd']).unwrap_or(number);
    number.ends_with(|c: char| c.is_ascii_digit() || c == '.') && number.parse::<f64>().is_ok()
}
