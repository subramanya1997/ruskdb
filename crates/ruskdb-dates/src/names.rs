//! Names of months, days, eras and parts of the day.

use crate::Locale;
use crate::pattern::{Field, Width};

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const NUMBERS: [&str; 12] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12"];

/// The name of a value, or `None` for one that is out of range.
pub(crate) fn name(field: Field, value: i64, width: Width, locale: Locale) -> Option<&'static str> {
    let index = usize::try_from(value).ok()?;
    let full = width == Width::Full && locale == Locale::English;
    let short = |names: &[&'static str]| {
        let name = *names.get(index.checked_sub(1)?)?;
        let letters = match width {
            _ if full => name.len(),
            Width::Narrow => 1,
            _ => 3,
        };
        Some(&name[..letters])
    };
    match (field, locale) {
        (Field::Month, Locale::Root) if width == Width::Narrow => NUMBERS.get(index.checked_sub(1)?).copied(),
        (Field::Month, _) => short(&MONTHS),
        (Field::Weekday, _) => short(&DAYS),
        (Field::HalfDay, _) => ["AM", "PM"].get(index).copied(),
        (Field::Era, Locale::Root) => ["BCE", "CE"].get(index).copied(),
        (Field::Era, _) if full => ["Before Christ", "Anno Domini"].get(index).copied(),
        (Field::Era, _) if width == Width::Narrow => ["B", "A"].get(index).copied(),
        (Field::Era, _) => ["BC", "AD"].get(index).copied(),
        (Field::Quarter, _) => {
            let names = if full {
                ["1st quarter", "2nd quarter", "3rd quarter", "4th quarter"]
            } else if width == Width::Narrow {
                ["1", "2", "3", "4"]
            } else {
                ["Q1", "Q2", "Q3", "Q4"]
            };
            names.get(index.checked_sub(1)?).copied()
        }
        _ => None,
    }
}

/// The longest name that `text` starts with, as its value and length. If one
/// letter stands for several months or days, it is the last of them.
pub(crate) fn find(text: &[u8], field: Field, width: Width, locale: Locale) -> Option<(i64, usize)> {
    let names = (0..=12).filter_map(|value| Some((value, name(field, value, width, locale)?)));
    names
        .filter(|(_, name)| text.starts_with(name.as_bytes()))
        .max_by_key(|(_, name)| name.len())
        .map(|(value, name)| (value, name.len()))
}

/// A part of the day, by its minutes from and to which it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DayPeriod {
    pub from: i64,
    pub to: i64,
}

const NOON: i64 = 12 * 60;

/// Parts of the day with their full and narrow names, the exact times
/// first.
const PERIODS: [(DayPeriod, &str, &str); 6] = [
    (DayPeriod { from: 0, to: 0 }, "midnight", "mi"),
    (DayPeriod { from: NOON, to: NOON }, "noon", "n"),
    (DayPeriod { from: 0, to: NOON }, "in the morning", "in the morning"),
    (DayPeriod { from: NOON, to: 18 * 60 }, "in the afternoon", "in the afternoon"),
    (DayPeriod { from: 18 * 60, to: 21 * 60 }, "in the evening", "in the evening"),
    (DayPeriod { from: 21 * 60, to: 24 * 60 }, "at night", "at night"),
];
const ROOT_PERIODS: [(DayPeriod, &str); 2] =
    [(DayPeriod { from: 0, to: NOON }, "AM"), (DayPeriod { from: NOON, to: 24 * 60 }, "PM")];

impl DayPeriod {
    pub fn includes(self, minute: i64) -> bool {
        minute == self.from || (self.from..self.to).contains(&minute)
    }
}

/// The part of the day `minute` is in.
pub(crate) fn day_period(minute: i64, width: Width, locale: Locale) -> &'static str {
    if locale == Locale::Root {
        return ROOT_PERIODS[usize::from(minute >= NOON)].1;
    }
    let found = PERIODS.iter().find(|(period, ..)| period.includes(minute));
    found.map_or("", |&(_, full, narrow)| if width == Width::Narrow { narrow } else { full })
}

pub(crate) fn find_day_period(text: &[u8], width: Width, locale: Locale) -> Option<(DayPeriod, usize)> {
    let starts = |name: &str| text.starts_with(name.as_bytes());
    if locale == Locale::Root {
        return ROOT_PERIODS.iter().find(|p| starts(p.1)).map(|&(period, name)| (period, name.len()));
    }
    let names =
        PERIODS.iter().map(|&(p, full, narrow)| (p, if width == Width::Narrow { narrow } else { full }));
    names.filter(|(_, name)| starts(name)).max_by_key(|(_, n)| n.len()).map(|(p, name)| (p, name.len()))
}
