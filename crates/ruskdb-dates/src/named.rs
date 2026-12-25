//! Elasticsearch's named formats: what each one reads, and how it prints.
//!
//! They are written as custom patterns, with some more parts in braces for
//! what the letters cannot say.

use crate::iso::{Iso, Part, Zone};
use crate::pattern::{Field, Item, Minutes, Sign};
use crate::resolve::Overflow;

/// How a named format reads a text.
#[derive(Clone, Copy)]
pub(crate) enum Read {
    Iso(Iso),
    Pattern(&'static str, Overflow),
    /// The same, with upper and lower case letters alike.
    AnyCase(&'static str),
}

pub(crate) struct Named {
    pub read: Read,
    pub print: &'static str,
}

/// What a part in braces stands for.
pub(crate) fn part(name: &str) -> Option<Item> {
    let number = |field, min, max, sign| Some(Item::Number { field, min, max, sign, reserved: 0 });
    let offset = |minutes, colon, zero| Item::Offset { minutes, seconds: false, colon, zero };
    let either = |a, b| Some(Item::Either(Box::new([a, b])));
    match name {
        "year" => number(Field::Year, 1, 9, Sign::Minus),
        "year4" => number(Field::Year, 4, 4, Sign::Minus),
        "years" => number(Field::Year, 4, 10, Sign::Minus),
        "month" => number(Field::Month, 1, 2, Sign::Never),
        "day" => number(Field::Day, 1, 2, Sign::Never),
        "yearday" => number(Field::DayOfYear, 1, 3, Sign::Never),
        "weekyear" => number(Field::WeekYear, 1, 9, Sign::Minus),
        "weekyears" => number(Field::WeekYear, 4, 10, Sign::Minus),
        "weekyear4" => number(Field::WeekYear, 4, 4, Sign::Never),
        "week" => number(Field::Week, 1, 2, Sign::Never),
        "weeks" => number(Field::Week, 1, 19, Sign::Minus),
        "weekday" => number(Field::Weekday, 1, 19, Sign::Minus),
        "hour" => number(Field::Hour, 1, 2, Sign::Never),
        "minute" => number(Field::Minute, 1, 2, Sign::Never),
        "second" => number(Field::Second, 1, 2, Sign::Never),
        "fraction" => Some(Item::Fraction { min: 1, max: 9, point: Some('.') }),
        "comma" => Some(Item::Fraction { min: 1, max: 9, point: Some(',') }),
        "millis" => Some(Item::Fraction { min: 1, max: 3, point: Some('.') }),
        "nanos" => Some(Item::Fraction { min: 3, max: 9, point: Some('.') }),
        "zone" => either(Item::ZoneId, offset(Minutes::IfAny, false, "Z")),
        "offset" => either(offset(Minutes::Always, true, "Z"), offset(Minutes::IfAny, false, "Z")),
        _ => None,
    }
}

pub(crate) fn find(name: &str) -> Option<Named> {
    use Overflow::{Carry, Clamp, Refuse};
    use Part::{Fraction, Month, Second, Year};
    use Read::AnyCase;

    let iso = |from, to, zone| Read::Iso(Iso::new(from, to, zone));
    let no_zone = |from, to| iso(from, to, Zone::None);
    let read = |pattern| Read::Pattern(pattern, Refuse);
    let (read, print) = match name {
        "strict_date_optional_time" | "iso8601" => (Read::Iso(Iso::DEFAULT), "uuuu-MM-dd'T'HH:mm:ss.SSSXXX"),
        "strict_date_optional_time_nanos" => {
            (Read::Iso(Iso { whole_time: true, ..Iso::DEFAULT }), "uuuu-MM-dd'T'HH:mm:ss{nanos}XXX")
        }
        "date_optional_time" => (
            read("{year}[-{month}[-{day}]]['T'[{hour}[:{minute}[:{second}][{fraction}][{comma}][VV][X]]]]"),
            "uuuu-MM-dd'T'HH:mm:ss.SSSXXX",
        ),
        "basic_date" => (read("{year4}MM{day}"), "{years}MMdd"),
        "basic_date_time" => (read("{year4}MMdd'T'HHmmss{fraction}{zone}"), "{years}MMdd'T'HHmmss.SSSXXX"),
        "basic_date_time_no_millis" => (read("{year4}MMdd'T'HHmmss{zone}"), "{years}MMdd'T'HHmmssXXX"),
        "basic_ordinal_date" => (read("uuuuDDD"), "uuuuDDD"),
        "basic_ordinal_date_time" => (read("yyyyDDD'T'HHmmss{fraction}{zone}"), "uuuuDDD'T'HHmmss.SSSXXX"),
        "basic_ordinal_date_time_no_millis" => (read("uuuuDDD'T'HHmmss{zone}"), "uuuuDDD'T'HHmmssXXX"),
        "basic_time" => (read("HHmmss{fraction}{zone}"), "HHmmss.SSSXXX"),
        "basic_time_no_millis" => (read("HHmmss{zone}"), "HHmmssXXX"),
        "basic_t_time" => (Read::Pattern("'T'HHmmss{fraction}{zone}", Clamp), "'T'HHmmss.SSSXXX"),
        "basic_t_time_no_millis" => (read("'T'HHmmss{zone}"), "'T'HHmmssXXX"),
        "basic_week_date" => (read("{weekyear}'W'ww{weekday}"), "{weekyears}'W'wwe"),
        "strict_basic_week_date" => (read("{weekyear4}'W'ww{weekday}"), "{weekyears}'W'wwe"),
        "basic_week_date_time" => {
            (read("{weekyear}'W'ww{weekday}'T'HHmmss{fraction}{zone}"), "{weekyears}'W'wwe'T'HHmmss.SSSX")
        }
        "strict_basic_week_date_time" => {
            (read("{weekyear4}'W'ww{weekday}'T'HHmmss{fraction}{zone}"), "{weekyears}'W'wwe'T'HHmmss.SSSX")
        }
        "basic_week_date_time_no_millis" => {
            (read("{weekyear}'W'ww{weekday}'T'HHmmss{zone}"), "{weekyears}'W'wwe'T'HHmmssX")
        }
        "strict_basic_week_date_time_no_millis" => {
            (read("{weekyears}'W'ww{weekday}'T'HHmmss{zone}"), "{weekyears}'W'wwe'T'HHmmssXXX")
        }
        "date" => (read("{year}[-{month}[-{day}]]"), "uuuu-MM-dd"),
        "strict_date" => (Read::Pattern("uuuu-MM-dd", Carry), "uuuu-MM-dd"),
        "year_month_day" => (read("{year}-M-d"), "{year4}-MM-dd"),
        "strict_year_month_day" => (read("{year4}[-MM[-dd]]"), "{year4}-MM-dd"),
        "year_month" => (read("u-M"), "uuuu-MM"),
        "strict_year_month" => (no_zone(Month, Month), "uuuu-MM"),
        "year" => (read("u"), "u"),
        "strict_year" => (no_zone(Year, Year), "uuuu"),
        "date_hour" => (read("{year}[-{month}[-{day}]]'T'{hour}"), "uuuu-MM-dd'T'HH"),
        "strict_date_hour" => (Read::Pattern("uuuu-MM-dd'T'HH", Clamp), "uuuu-MM-dd'T'HH"),
        "date_hour_minute" => (read("{year}[-{month}[-{day}]]'T'{hour}:{minute}"), "uuuu-MM-dd'T'HH:mm"),
        "strict_date_hour_minute" => (Read::Pattern("uuuu-MM-dd'T'HH:mm", Clamp), "uuuu-MM-dd'T'HH:mm"),
        "date_hour_minute_second" => {
            (read("{year}[-{month}[-{day}]]'T'{hour}:{minute}:{second}"), "uuuu-MM-dd'T'HH:mm:ss")
        }
        "strict_date_hour_minute_second" => (no_zone(Second, Second), "uuuu-MM-dd'T'HH:mm:ss"),
        "date_hour_minute_second_fraction" => (
            read("{year}[-{month}[-{day}]]'T'{hour}:{minute}:{second}{fraction}"),
            "{year4}-MM-dd'T'HH:mm:ss.SSS",
        ),
        "date_hour_minute_second_millis" => (
            read("{year}[-{month}[-{day}]]'T'{hour}:{minute}:{second}{millis}"),
            "{year4}-MM-dd'T'HH:mm:ss.SSS",
        ),
        "strict_date_hour_minute_second_fraction" | "strict_date_hour_minute_second_millis" => {
            (no_zone(Fraction, Fraction), "{year4}-MM-dd'T'HH:mm:ss.SSS")
        }
        "date_time" => (
            read("{year}[-{month}[-{day}]]'T'{hour}:{minute}[:{second}{fraction}]{offset}"),
            "uuuu-MM-dd'T'HH:mm:ss.SSSXXX",
        ),
        "strict_date_time" => (iso(Second, Fraction, Zone::Required), "uuuu-MM-dd'T'HH:mm:ss{nanos}XXX"),
        "date_time_no_millis" => {
            (read("{year}[-{month}[-{day}]]'T'{hour}:{minute}[:{second}][{zone}]"), "uuuu-MM-dd'T'HH:mm:ssVV")
        }
        "strict_date_time_no_millis" => (iso(Second, Second, Zone::Required), "uuuu-MM-dd'T'HH:mm:ssXXX"),
        "hour" => (read("{hour}"), "HH"),
        "strict_hour" => (Read::Pattern("HH", Clamp), "HH"),
        "hour_minute" => (read("{hour}:{minute}"), "HH:mm"),
        "strict_hour_minute" => (Read::Pattern("HH:mm", Clamp), "HH:mm"),
        "hour_minute_second" => (read("{hour}:{minute}:{second}"), "HH:mm:ss"),
        "strict_hour_minute_second" => (read("HH:mm:ss"), "HH:mm:ss"),
        "hour_minute_second_fraction" => (read("{hour}:{minute}:{second}{fraction}"), "HH:mm:ss.SSS"),
        "hour_minute_second_millis" => (read("{hour}:{minute}:{second}{millis}"), "HH:mm:ss.SSS"),
        "strict_hour_minute_second_fraction" | "strict_hour_minute_second_millis" => {
            (read("HH:mm:ss{fraction}"), "HH:mm:ss.SSS")
        }
        "ordinal_date" => (read("uuuu-{yearday}"), "uuuu-DDD"),
        "strict_ordinal_date" => (read("{year4}-DDD"), "uuuu-DDD"),
        "ordinal_date_time" => (
            read("uuuu-{yearday}'T'{hour}:{minute}[:{second}{fraction}]{zone}"),
            "{year4}-DDD'T'HH:mm:ss{nanos}XXX",
        ),
        "strict_ordinal_date_time" => {
            (read("{year4}-DDD'T'HH:mm[:ss{fraction}]{zone}"), "{year4}-DDD'T'HH:mm:ss{nanos}XXX")
        }
        "ordinal_date_time_no_millis" => {
            (read("uuuu-{yearday}'T'{hour}:{minute}:{second}{zone}"), "{year4}-DDD'T'HH:mm:ssXXX")
        }
        "strict_ordinal_date_time_no_millis" => {
            (read("{year4}-DDD'T'HH:mm:ss{zone}"), "{year4}-DDD'T'HH:mm:ssXXX")
        }
        "time" => (read("{hour}:{minute}:{second}{fraction}{zone}"), "HH:mm:ss.SSSXXX"),
        "strict_time" => (read("HH:mm:ss{fraction}{zone}"), "HH:mm:ss.SSSXXX"),
        "time_no_millis" => (read("{hour}:{minute}:{second}{zone}"), "HH:mm:ssXXX"),
        "strict_time_no_millis" => (read("HH:mm:ss{zone}"), "HH:mm:ssXXX"),
        "t_time" => (read("'T'{hour}:{minute}:{second}{fraction}{zone}"), "'T'HH:mm:ss.SSSXXX"),
        "strict_t_time" => (read("'T'HH:mm:ss{fraction}{zone}"), "'T'HH:mm:ss.SSSXXX"),
        "t_time_no_millis" => (read("'T'{hour}:{minute}:{second}{zone}"), "'T'HH:mm:ssXXX"),
        "strict_t_time_no_millis" => (read("'T'HH:mm:ss{zone}"), "'T'HH:mm:ssXXX"),
        "week_date" => (read("YYYY-'W'{week}-e"), "YYYY-'W'ww-e"),
        "strict_week_date" => (AnyCase("YYYY-'W'ww-e"), "YYYY-'W'ww-e"),
        "week_date_time" => (
            read("YYYY-'W'{week}-e'T'{hour}:{minute}:{second}{fraction}{zone}"),
            "YYYY-'W'ww-e'T'HH:mm:ss.SSSXXX",
        ),
        "strict_week_date_time" => {
            (AnyCase("YYYY-'W'ww-e'T'HH:mm:ss{fraction}{zone}"), "YYYY-'W'ww-e'T'HH:mm:ss.SSSXXX")
        }
        "week_date_time_no_millis" => {
            (read("YYYY-'W'{week}-e'T'{hour}:{minute}:{second}{zone}"), "YYYY-'W'ww-e'T'HH:mm:ssXXX")
        }
        "strict_week_date_time_no_millis" => {
            (AnyCase("YYYY-'W'ww-e'T'HH:mm:ss{zone}"), "YYYY-'W'ww-e'T'HH:mm:ssXXX")
        }
        "weekyear" => (read("Y"), "Y"),
        "strict_weekyear" => (read("YYYY"), "YYYY"),
        "weekyear_week" => (read("{weekyear}-'W'{weeks}"), "YYYY-'W'ww"),
        "strict_weekyear_week" => (read("YYYY-'W'ww"), "YYYY-'W'ww"),
        "weekyear_week_day" => (read("{weekyear}-'W'{weeks}-{weekday}"), "YYYY-'W'ww-e"),
        "strict_weekyear_week_day" => (read("YYYY-'W'ww-{weekday}"), "YYYY-'W'ww-e"),
        _ => return None,
    };
    Some(Named { read, print })
}
