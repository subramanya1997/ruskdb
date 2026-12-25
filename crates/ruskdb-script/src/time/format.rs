//! `DateTimeFormatter`: patterns, and writing points in time by them. The
//! usual letters are known; names are English.

use crate::error::{Result, Thrown, date_time, illegal_argument, null_pointer};
use crate::text::Out;
use crate::time::calendar::{DateTime, Time};
use crate::time::names::{self, Style};
use crate::time::zone::{Zone, show_offset};
use crate::time::{Field, Temporal};
use crate::types::{self, ClassId};
use crate::value::{Object, Value};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Literal(String),
    /// Digits, padded with zeros to a width. A sign is only shown for years.
    Number {
        field: Field,
        min: usize,
        max: usize,
    },
    /// The last two digits of a year, read as 2000 to 2099.
    Reduced(Field),
    /// The first digits of a fraction of a second.
    Fraction {
        min: usize,
        max: usize,
        point: bool,
    },
    Name(Field, Style),
    Offset {
        parts: OffsetStyle,
        zero: &'static str,
    },
    /// `GMT+8` or `GMT+08:00`
    LocalizedOffset(bool),
    ZoneId,
    /// A zone's name, long or short.
    ZoneName(bool),
    /// Left out when a field is missing, and may be missing when read.
    Optional(Vec<Item>),
    /// All of `ISO_INSTANT`.
    Instant,
    /// Spaces before the next item up to a width.
    Pad(usize, Box<Item>),
}

/// How an offset is written: `+HH`, `+HHmm`, `+HH:MM` and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OffsetStyle {
    pub colon: bool,
    /// Minutes are left out when zero.
    pub short: bool,
    pub seconds: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Formatter {
    pub items: Vec<Item>,
    pub zone: Option<Zone>,
    pub ignore_case: bool,
}

const ISO_OFFSET: Item =
    Item::Offset { parts: OffsetStyle { colon: true, short: false, seconds: true }, zero: "Z" };

fn number(field: Field, width: usize) -> Item {
    Item::Number { field, min: width, max: width }
}

fn literal(text: &str) -> Item {
    Item::Literal(text.to_string())
}

fn local_date() -> Vec<Item> {
    vec![
        Item::Number { field: Field::Year, min: 4, max: 10 },
        literal("-"),
        number(Field::MonthOfYear, 2),
        literal("-"),
        number(Field::DayOfMonth, 2),
    ]
}

fn local_time() -> Vec<Item> {
    let second = vec![
        literal(":"),
        number(Field::SecondOfMinute, 2),
        Item::Optional(vec![Item::Fraction { min: 0, max: 9, point: true }]),
    ];
    vec![number(Field::HourOfDay, 2), literal(":"), number(Field::MinuteOfHour, 2), Item::Optional(second)]
}

fn local_date_time() -> Vec<Item> {
    [local_date(), vec![literal("T")], local_time()].concat()
}

fn region() -> Item {
    Item::Optional(vec![literal("["), Item::ZoneId, literal("]")])
}

impl Formatter {
    fn new(items: Vec<Item>) -> Formatter {
        Formatter { items, zone: None, ignore_case: true }
    }

    /// The constants of `DateTimeFormatter`.
    pub fn constant(name: &str) -> Option<Formatter> {
        let with = |mut items: Vec<Item>, more: Vec<Item>| {
            items.extend(more);
            items
        };
        let offset = || Item::Optional(vec![ISO_OFFSET]);
        Some(Self::new(match name {
            "ISO_LOCAL_DATE" => local_date(),
            "ISO_LOCAL_TIME" => local_time(),
            "ISO_LOCAL_DATE_TIME" => local_date_time(),
            "ISO_OFFSET_DATE" => with(local_date(), vec![ISO_OFFSET]),
            "ISO_OFFSET_TIME" => with(local_time(), vec![ISO_OFFSET]),
            "ISO_OFFSET_DATE_TIME" => with(local_date_time(), vec![ISO_OFFSET]),
            "ISO_ZONED_DATE_TIME" => with(local_date_time(), vec![ISO_OFFSET, region()]),
            "ISO_DATE" => with(local_date(), vec![offset()]),
            "ISO_TIME" => with(local_time(), vec![offset()]),
            "ISO_DATE_TIME" => with(local_date_time(), vec![Item::Optional(vec![ISO_OFFSET, region()])]),
            "ISO_INSTANT" => vec![Item::Instant],
            "ISO_ORDINAL_DATE" => vec![
                Item::Number { field: Field::Year, min: 4, max: 10 },
                literal("-"),
                number(Field::DayOfYear, 3),
                offset(),
            ],
            "ISO_WEEK_DATE" => vec![
                Item::Number { field: Field::WeekBasedYear, min: 4, max: 10 },
                literal("-W"),
                number(Field::WeekOfWeekBasedYear, 2),
                literal("-"),
                number(Field::DayOfWeek, 1),
                offset(),
            ],
            "BASIC_ISO_DATE" => vec![
                number(Field::Year, 4),
                number(Field::MonthOfYear, 2),
                number(Field::DayOfMonth, 2),
                Item::Optional(vec![Item::Offset {
                    parts: OffsetStyle { colon: false, short: false, seconds: true },
                    zero: "Z",
                }]),
            ],
            "RFC_1123_DATE_TIME" => vec![
                Item::Optional(vec![Item::Name(Field::DayOfWeek, Style::Short), literal(", ")]),
                Item::Number { field: Field::DayOfMonth, min: 1, max: 2 },
                literal(" "),
                Item::Name(Field::MonthOfYear, Style::Short),
                literal(" "),
                number(Field::Year, 4),
                literal(" "),
                number(Field::HourOfDay, 2),
                literal(":"),
                number(Field::MinuteOfHour, 2),
                Item::Optional(vec![literal(":"), number(Field::SecondOfMinute, 2)]),
                literal(" "),
                Item::Offset {
                    parts: OffsetStyle { colon: false, short: false, seconds: false },
                    zero: "GMT",
                },
            ],
            _ => return None,
        }))
    }

    pub fn pattern(pattern: &str) -> Result<Formatter> {
        let letters: Vec<char> = pattern.chars().collect();
        let mut at = 0;
        // Sections in `[...]` that are still open, outermost first.
        let mut open: Vec<Vec<Item>> = vec![Vec::new()];
        while at < letters.len() {
            let letter = letters[at];
            let mut count = letters[at..].iter().take_while(|c| **c == letter).count();
            let item = match letter {
                'p' => {
                    at += count;
                    let padded = letters.get(at).copied().filter(char::is_ascii_alphabetic);
                    let Some(padded) = padded else {
                        return Err(illegal_argument(format!(
                            "Pad letter 'p' must be followed by valid pad pattern: {pattern}"
                        )));
                    };
                    let width = count;
                    count = letters[at..].iter().take_while(|c| **c == padded).count();
                    Item::Pad(width, Box::new(item(padded, count)?))
                }
                'A'..='Z' | 'a'..='z' => item(letter, count)?,
                '\'' => {
                    let (text, end) = quoted(&letters, at, pattern)?;
                    at = end;
                    count = 0;
                    Item::Literal(text)
                }
                '[' => {
                    open.push(Vec::new());
                    if open.len() > 100 {
                        return Err(illegal_argument("Pattern has too many optional sections"));
                    }
                    at += 1;
                    continue;
                }
                ']' => {
                    let Some(section) = open.pop().filter(|_| !open.is_empty()) else {
                        return Err(illegal_argument("Pattern invalid as it contains ] without previous ["));
                    };
                    count = 1;
                    Item::Optional(section)
                }
                '{' | '}' | '#' => {
                    return Err(illegal_argument(format!("Pattern includes reserved character: '{letter}'")));
                }
                other => Item::Literal(other.to_string().repeat(count)),
            };
            at += count;
            if let Some(items) = open.last_mut() {
                items.push(item);
            }
        }
        // Sections left open end with the pattern.
        while open.len() > 1 {
            let section = open.pop().unwrap_or_default();
            if let Some(items) = open.last_mut() {
                items.push(Item::Optional(section));
            }
        }
        Ok(Formatter { items: open.pop().unwrap_or_default(), zone: None, ignore_case: false })
    }

    pub fn format(&self, at: &Temporal) -> Result<String> {
        let moved;
        let mut at = at;
        if let Some(zone) = &self.zone
            && let Some(instant) = at.instant()?
        {
            moved = Temporal::at_zone(instant, zone.clone())?;
            at = &moved;
        }
        let mut out = String::new();
        write_all(&self.items, at, &mut out)?;
        Ok(out)
    }
}

/// `'text'`, in which two quotes stand for one.
fn quoted(letters: &[char], start: usize, pattern: &str) -> Result<(String, usize)> {
    let mut text = String::new();
    let mut at = start + 1;
    loop {
        match (letters.get(at), letters.get(at + 1)) {
            (Some('\''), Some('\'')) => {
                text.push('\'');
                at += 2;
            }
            (Some('\''), _) => {
                let text = if at == start + 1 { "'".to_string() } else { text };
                return Ok((text, at + 1));
            }
            (Some(c), _) => {
                text.push(*c);
                at += 1;
            }
            (None, _) => {
                return Err(illegal_argument(format!(
                    "Pattern ends with an incomplete string literal: {pattern}"
                )));
            }
        }
    }
}

fn item(letter: char, count: usize) -> Result<Item> {
    let too_many = || illegal_argument(format!("Too many pattern letters: {letter}"));
    let up_to = |field, most: usize| {
        if count > most {
            return Err(too_many());
        }
        Ok(Item::Number { field, min: count, max: if count == 1 { 19 } else { most.max(count) } })
    };
    let two = |field| match count {
        1 => Ok(Item::Number { field, min: 1, max: 2 }),
        2 => Ok(number(field, 2)),
        _ => Err(too_many()),
    };
    let text = |field, number_up_to: usize| match count {
        1 if number_up_to > 0 => Ok(Item::Number { field, min: 1, max: 2 }),
        2 if number_up_to > 0 => Ok(number(field, 2)),
        1..=3 => Ok(Item::Name(field, Style::Short)),
        4 => Ok(Item::Name(field, Style::Full)),
        5 => Ok(Item::Name(field, Style::Narrow)),
        _ => Err(too_many()),
    };
    let year = |field| match count {
        2 => Ok(Item::Reduced(field)),
        1..=19 => Ok(Item::Number { field, min: count, max: 19 }),
        _ => Err(too_many()),
    };
    let offset =
        |colon, short, seconds, zero| Item::Offset { parts: OffsetStyle { colon, short, seconds }, zero };
    match letter {
        'G' => text(Field::Era, 0),
        'u' => year(Field::Year),
        'y' => year(Field::YearOfEra),
        'Y' => year(Field::WeekBasedYear),
        'D' => match count {
            1 => Ok(Item::Number { field: Field::DayOfYear, min: 1, max: 3 }),
            2 | 3 => Ok(Item::Number { field: Field::DayOfYear, min: count, max: 3 }),
            _ => Err(too_many()),
        },
        'M' | 'L' => text(Field::MonthOfYear, 2),
        'd' => two(Field::DayOfMonth),
        'Q' | 'q' => text(Field::QuarterOfYear, 2),
        'w' => two(Field::WeekOfWeekBasedYear),
        'W' => match count {
            1 => Ok(Item::Number { field: Field::AlignedWeekOfMonth, min: 1, max: 1 }),
            _ => Err(too_many()),
        },
        'E' => text(Field::DayOfWeek, 0),
        'e' | 'c' => text(Field::DayOfWeek, 2),
        'F' => up_to(Field::AlignedWeekOfMonth, 1),
        'a' => match count {
            1 => Ok(Item::Name(Field::AmPmOfDay, Style::Short)),
            _ => Err(too_many()),
        },
        'h' => two(Field::ClockHourOfAmPm),
        'K' => two(Field::HourOfAmPm),
        'k' => two(Field::ClockHourOfDay),
        'H' => two(Field::HourOfDay),
        'm' => two(Field::MinuteOfHour),
        's' => two(Field::SecondOfMinute),
        'S' if count <= 9 => Ok(Item::Fraction { min: count, max: count, point: false }),
        'A' => up_to(Field::MilliOfDay, 19),
        'n' => up_to(Field::NanoOfSecond, 19),
        'N' => up_to(Field::NanoOfDay, 19),
        'V' if count == 2 => Ok(Item::ZoneId),
        'V' => Err(illegal_argument(format!("Pattern letter count must be 2: {letter}"))),
        'z' | 'v' => match count {
            1..=3 => Ok(Item::ZoneName(false)),
            4 => Ok(Item::ZoneName(true)),
            _ => Err(too_many()),
        },
        'O' => match count {
            1 => Ok(Item::LocalizedOffset(false)),
            4 => Ok(Item::LocalizedOffset(true)),
            _ => Err(illegal_argument(format!("Pattern letter count must be 1 or 4: {letter}"))),
        },
        'X' | 'x' => {
            let zero = |plain| if letter == 'X' { "Z" } else { plain };
            match count {
                1 => Ok(offset(false, true, false, zero("+00"))),
                2 => Ok(offset(false, false, false, zero("+0000"))),
                3 => Ok(offset(true, false, false, zero("+00:00"))),
                4 => Ok(offset(false, false, true, zero("+0000"))),
                5 => Ok(offset(true, false, true, zero("+00:00"))),
                _ => Err(too_many()),
            }
        }
        'Z' => match count {
            1..=3 => Ok(offset(false, false, false, "+0000")),
            4 => Ok(Item::LocalizedOffset(true)),
            5 => Ok(offset(true, false, true, "Z")),
            _ => Err(too_many()),
        },
        'S' => {
            Err(illegal_argument(format!("The fraction width must be from 1 to 9 inclusive but was {count}")))
        }
        _ => Err(illegal_argument(format!("Unknown pattern letter: {letter}"))),
    }
}

fn write_all(items: &[Item], at: &Temporal, out: &mut String) -> Result<()> {
    items.iter().try_for_each(|item| write(item, at, out))
}

fn missing_zone() -> Thrown {
    date_time("Unable to extract ZoneId from temporal")
}

fn write(item: &Item, at: &Temporal, out: &mut String) -> Result<()> {
    match item {
        Item::Literal(text) => out.push_str(text),
        Item::Number { field, min, max } => {
            let value = at.get(*field)?;
            let digits = value.unsigned_abs().to_string();
            if digits.len() > *max {
                return Err(date_time(format!(
                    "Field {} cannot be printed as the value {value} exceeds the maximum print width of {max}",
                    field.name()
                )));
            }
            if value < 0 {
                out.push('-');
            } else if *min >= 4 && *max > *min && digits.len() > *min {
                out.push('+');
            }
            out.push_str(&format!("{digits:0>min$}"));
        }
        Item::Reduced(field) => out.push_str(&format!("{:02}", at.get(*field)?.unsigned_abs() % 100)),
        Item::Fraction { min, max, point } => {
            let digits = format!("{:09}", at.get(Field::NanoOfSecond)?);
            let used = digits.trim_end_matches('0').len().clamp(*min, *max);
            if used > 0 {
                if *point {
                    out.push('.');
                }
                out.push_str(&digits[..used]);
            }
        }
        Item::Name(field, style) => {
            let value = at.get(*field)?;
            out.push_str(&names::name(*field, value, *style).unwrap_or_else(|| value.to_string()));
        }
        Item::Offset { parts, zero } => {
            let offset = at.get(Field::OffsetSeconds)? as i32;
            out.push_str(&if offset == 0 { zero.to_string() } else { offset_text(offset, *parts) });
        }
        Item::LocalizedOffset(full) => {
            let offset = at.get(Field::OffsetSeconds)? as i32;
            out.push_str("GMT");
            if offset != 0 {
                let parts = OffsetStyle { colon: true, short: false, seconds: false };
                let text = offset_text(offset, parts);
                let (hours, minutes) = text.split_at(3);
                let hours = if *full { hours.to_string() } else { hours.replacen('0', "", 1) };
                out.push_str(&hours);
                out.push_str(if *full || minutes != ":00" { minutes } else { "" });
            }
        }
        Item::ZoneId => out.push_str(&at.zone().ok_or_else(missing_zone)?.id()),
        Item::ZoneName(long) => {
            let zone = at.zone().ok_or_else(missing_zone)?;
            out.push_str(&zone_name(&zone, at, *long)?);
        }
        Item::Optional(items) => {
            let before = out.len();
            if write_all(items, at, out).is_err() {
                out.truncate(before);
            }
        }
        Item::Instant => match at.instant()? {
            Some(instant) => out.push_str(&instant.show()),
            None => return Err(Field::InstantSeconds.unsupported()),
        },
        Item::Pad(width, inner) => {
            let mut text = String::new();
            write(inner, at, &mut text)?;
            if text.len() > *width {
                return Err(date_time(format!(
                    "Cannot print as output of {} characters exceeds pad width of {width}",
                    text.len()
                )));
            }
            out.push_str(&format!("{text:>width$}"));
        }
    }
    Ok(())
}

fn zone_name(zone: &Zone, at: &Temporal, long: bool) -> Result<String> {
    let instant = at.instant()?;
    let id = zone.id();
    if long {
        let daylight = instant.map(|at| zone.is_daylight_at(at));
        if let Some(name) = names::zone(&id, daylight) {
            return Ok(name.to_string());
        }
    }
    Ok(match instant {
        Some(at) => zone.abbreviation_at(at),
        None => id,
    })
}

fn offset_text(offset: i32, parts: OffsetStyle) -> String {
    let full = if offset == 0 { "+00:00".to_string() } else { show_offset(offset) };
    let mut text = full;
    if !parts.seconds {
        text.truncate(6);
    }
    if parts.short && text.ends_with(":00") {
        text.truncate(3);
    }
    if parts.colon { text } else { text.replace(':', "") }
}

impl Object for Formatter {
    fn class(&self) -> ClassId {
        types::DATE_TIME_FORMATTER
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        self.items.iter().try_for_each(|item| out.push(&describe(item)))
    }
}

/// How Java shows a formatter: by the parts it is built of.
fn describe(item: &Item) -> String {
    match item {
        Item::Literal(text) if text == "'" => "''".to_string(),
        Item::Literal(text) => format!("'{text}'"),
        Item::Number { field, min: 1, max: 19 } => format!("Value({})", field.name()),
        Item::Number { field, min, max } if min == max => format!("Value({},{min})", field.name()),
        Item::Number { field, min, max } => {
            let sign = if *min >= 4 { "EXCEEDS_PAD" } else { "NOT_NEGATIVE" };
            format!("Value({},{min},{max},{sign})", field.name())
        }
        Item::Reduced(field) => format!("ReducedValue({},2,2,2000-01-01)", field.name()),
        Item::Fraction { min, max, point } => {
            format!("Fraction(NanoOfSecond,{min},{max}{})", if *point { ",DecimalPoint" } else { "" })
        }
        Item::Name(field, Style::Full) => format!("Text({})", field.name()),
        Item::Name(field, style) => format!("Text({},{})", field.name(), format!("{style:?}").to_uppercase()),
        Item::Offset { parts, zero } => {
            let colon = if parts.colon { ":" } else { "" };
            let minutes = if parts.short { "mm" } else { "MM" };
            let seconds = if parts.seconds { format!("{colon}ss") } else { String::new() };
            format!("Offset(+HH{colon}{minutes}{seconds},'{zero}')")
        }
        Item::LocalizedOffset(full) => format!("LocalizedOffset({})", if *full { "FULL" } else { "SHORT" }),
        Item::ZoneId => "ZoneId()".to_string(),
        Item::ZoneName(long) => format!("ZoneText({})", if *long { "FULL" } else { "SHORT" }),
        Item::Optional(items) => format!("[{}]", items.iter().map(describe).collect::<String>()),
        Item::Instant => "Instant()".to_string(),
        Item::Pad(width, inner) => format!("Pad({},{width})", describe(inner)),
    }
}

/// The formatter in an argument.
pub(crate) fn formatter(value: &Value) -> Result<&Formatter> {
    value.as_obj::<Formatter>().ok_or_else(|| null_pointer("formatter"))
}

/// The text of a date or time in JSON: at least milliseconds, with an offset
/// but without the name of a zone.
pub(crate) fn for_json(value: &Temporal) -> Option<String> {
    let clock = |time: Time| {
        let nano = time.nano();
        let fraction =
            if nano % 1_000_000 == 0 { format!("{:03}", nano / 1_000_000) } else { format!("{nano:09}") };
        format!("{:02}:{:02}:{:02}.{fraction}", time.hour(), time.minute(), time.second())
    };
    let whole = |at: &DateTime, offset: &str| format!("{}T{}{offset}", at.date, clock(at.time));
    Some(match value {
        Temporal::Date(date) => date.to_string(),
        Temporal::Time(time) => clock(*time),
        Temporal::DateTime(at) => whole(at, "Z"),
        Temporal::Zoned(at, offset, _) | Temporal::Offset(at, offset) => {
            whole(at, &crate::time::zone::show_offset(*offset))
        }
        Temporal::Instant(at) => whole(&DateTime::from_seconds(at.seconds, at.nanos).ok()?, "Z"),
        Temporal::Year(_) | Temporal::Weekday(_) | Temporal::Month(_) => {
            return Value::obj(value.clone()).to_text().ok().map(|text| text.to_string());
        }
        Temporal::YearMonth(..) | Temporal::Parsed(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::calendar::{Date, DateTime, Time};

    fn show(pattern: &str) -> String {
        let local = DateTime {
            date: Date::new(2024, 2, 9).unwrap(),
            time: Time::new(15, 4, 5, 120_000_000).unwrap(),
        };
        let at = Temporal::local_at_zone(local, Zone::named("America/New_York").unwrap(), None).unwrap();
        Formatter::pattern(pattern).unwrap().format(&at).unwrap()
    }

    #[test]
    fn letters() {
        assert_eq!(show("yyyy-MM-dd'T'HH:mm:ss.SSSXXX"), "2024-02-09T15:04:05.120-05:00");
        assert_eq!(show("EEE, d MMMM yy h a"), "Fri, 9 February 24 3 PM");
        assert_eq!(show("ppd''z VV"), " 9'EST America/New_York");
        assert_eq!(show("O xx Q QQQ D"), "GMT-5 -0500 1 Q1 40");
    }

    #[test]
    fn mistakes_in_patterns() {
        for pattern in ["yyyy-bb", "'open", "a]", "ddd", "{", "pp"] {
            assert!(Formatter::pattern(pattern).is_err(), "{pattern}");
        }
    }
}
