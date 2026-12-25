//! Names of months, days and zones. Only English ones: other languages fall
//! back to them.

use crate::time::Field;
use crate::time::calendar::{MONTHS, WEEKDAYS, capitalized};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    Full,
    Short,
    Narrow,
}

/// The name of a field's value, for fields that have names.
pub(crate) fn name(field: Field, value: i64, style: Style) -> Option<String> {
    let at = usize::try_from(value).ok()?;
    let full = match field {
        Field::MonthOfYear => capitalized(MONTHS.get(at.checked_sub(1)?)?),
        Field::DayOfWeek => capitalized(WEEKDAYS.get(at.checked_sub(1)?)?),
        Field::AmPmOfDay => ["AM", "PM"].get(at)?.to_string(),
        Field::Era => match style {
            Style::Full => ["Before Christ", "Anno Domini"].get(at)?.to_string(),
            Style::Short => ["BC", "AD"].get(at)?.to_string(),
            Style::Narrow => ["B", "A"].get(at)?.to_string(),
        },
        Field::QuarterOfYear => match style {
            Style::Full => format!("{} quarter", ["1st", "2nd", "3rd", "4th"].get(at.checked_sub(1)?)?),
            Style::Short => format!("Q{at}"),
            Style::Narrow => at.to_string(),
        },
        _ => return None,
    };
    Some(match (field, style) {
        (Field::MonthOfYear | Field::DayOfWeek, Style::Short) => full[..3].to_string(),
        (Field::MonthOfYear | Field::DayOfWeek, Style::Narrow) => full[..1].to_string(),
        (Field::AmPmOfDay, Style::Narrow) => full[..1].to_ascii_lowercase(),
        _ => full,
    })
}

/// Finds which value's name a text begins with, and the length of the name.
pub(crate) fn find(field: Field, text: &str, style: Style, ignore_case: bool) -> Option<(i64, usize)> {
    let (low, high) = field.range();
    let begins = |name: &str| {
        text.get(..name.len()).is_some_and(|t| t == name || (ignore_case && t.eq_ignore_ascii_case(name)))
    };
    (low..=high)
        .filter_map(|value| name(field, value, style).filter(|n| begins(n)).map(|n| (value, n.len())))
        .max_by_key(|(_, len)| *len)
}

/// Standard, daylight and general names of the zones people print most.
/// Others are shown by the abbreviation the tz database has.
const ZONES: &[(&str, &str, &str, &str)] = &[
    ("Europe/", "Central European Standard Time", "Central European Summer Time", "Central European Time"),
    ("America/New_York", "Eastern Standard Time", "Eastern Daylight Time", "Eastern Time"),
    ("America/Chicago", "Central Standard Time", "Central Daylight Time", "Central Time"),
    ("America/Denver", "Mountain Standard Time", "Mountain Daylight Time", "Mountain Time"),
    ("America/Los_Angeles", "Pacific Standard Time", "Pacific Daylight Time", "Pacific Time"),
    ("Asia/Kolkata", "India Standard Time", "India Standard Time", "India Time"),
    ("Asia/Tokyo", "Japan Standard Time", "Japan Daylight Time", "Japan Time"),
    ("UTC", "Coordinated Universal Time", "Coordinated Universal Time", "Coordinated Universal Time"),
    ("Z", "Z", "Z", "Z"),
];

/// European zones that are not on Central European Time.
const NOT_CENTRAL: &[&str] = &[
    "London",
    "Dublin",
    "Lisbon",
    "Athens",
    "Helsinki",
    "Kiev",
    "Kyiv",
    "Riga",
    "Sofia",
    "Tallinn",
    "Vilnius",
    "Bucharest",
    "Chisinau",
    "Moscow",
    "Istanbul",
    "Minsk",
    "Samara",
    "Volgograd",
    "Saratov",
    "Kirov",
    "Ulyanovsk",
    "Astrakhan",
    "Simferopol",
    "Mariehamn",
    "Guernsey",
    "Jersey",
    "Isle_of_Man",
    "Kaliningrad",
    "Uzhgorod",
];

/// The long name of a zone. `daylight` is unset for a name that holds always.
pub(crate) fn zone(id: &str, daylight: Option<bool>) -> Option<&'static str> {
    if NOT_CENTRAL.iter().any(|city| id.ends_with(city)) {
        return None;
    }
    let row = ZONES.iter().find(|row| id == row.0 || (row.0.ends_with('/') && id.starts_with(row.0)))?;
    Some(match daylight {
        Some(false) => row.1,
        Some(true) => row.2,
        None => row.3,
    })
}
