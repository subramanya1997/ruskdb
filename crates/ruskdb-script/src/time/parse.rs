//! Reading points in time by a formatter, and putting the fields together.

use crate::error::{Result, Thrown, date_time_parse};
use crate::time::calendar::{Date, DateTime, Instant, Time, within};
use crate::time::format::{Formatter, Item, OffsetStyle};
use crate::time::names::{self, Style};
use crate::time::zone::{Zone, read_offset};
use crate::time::{Field, Temporal};
use crate::types::ClassId;

/// What was read. Dates and times are put together where the fields allow it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Parsed {
    fields: Vec<(Field, i64)>,
    pub date: Option<Date>,
    pub time: Option<Time>,
    pub offset: Option<i32>,
    pub zone: Option<Zone>,
}

impl Parsed {
    pub fn get(&self, field: Field) -> Option<i64> {
        self.fields.iter().find(|(f, _)| *f == field).map(|(_, v)| *v)
    }

    fn take(&mut self, field: Field) -> Option<i64> {
        let at = self.fields.iter().position(|(f, _)| *f == field)?;
        Some(self.fields.swap_remove(at).1)
    }

    fn set(&mut self, field: Field, value: i64) -> bool {
        match self.get(field) {
            Some(old) => old == value,
            None => {
                self.fields.push((field, value));
                true
            }
        }
    }

    pub fn instant(&self) -> Result<Option<Instant>> {
        let nanos = self.time.map_or(0, Time::nano);
        if let Some(seconds) = self.get(Field::InstantSeconds) {
            return Instant::new(seconds, nanos).map(Some);
        }
        let (Some(date), Some(time)) = (self.date, self.time) else { return Ok(None) };
        let local = DateTime { date, time };
        let offset = match (self.offset, &self.zone) {
            (Some(offset), _) => offset,
            (None, Some(zone)) => zone.resolve(local, None)?.1,
            _ => return Ok(None),
        };
        Instant::new(local.seconds() - offset as i64, nanos).map(Some)
    }

    pub fn show(&self) -> String {
        let fields: Vec<String> = self.fields.iter().map(|(f, v)| format!("{}={v}", f.name())).collect();
        let mut text = format!("{{{}}},ISO", fields.join(", "));
        if let Some(zone) = &self.zone {
            text.push_str(&format!(",{}", zone.id()));
        }
        match (self.date, self.time) {
            (Some(date), Some(time)) => text.push_str(&format!(" resolved to {}", DateTime { date, time })),
            (Some(date), None) => text.push_str(&format!(" resolved to {date}")),
            (None, Some(time)) => text.push_str(&format!(" resolved to {}", time.show())),
            _ => {}
        }
        text
    }

    /// Makes a date and a time of the fields.
    fn resolve(&mut self) -> Result<()> {
        for (field, value) in &self.fields {
            field.check(*value)?;
        }
        if let Some(offset) = self.take(Field::OffsetSeconds) {
            self.offset = Some(offset as i32);
        }
        if self.get(Field::InstantSeconds).is_some() {
            return self.resolve_instant();
        }
        self.resolve_time()?;
        self.resolve_date()
    }

    fn resolve_instant(&mut self) -> Result<()> {
        let nanos = self.take(Field::NanoOfSecond).unwrap_or(0);
        let seconds = self.get(Field::InstantSeconds).unwrap_or(0);
        let offset = self.offset.unwrap_or(0) as i64;
        let local = DateTime::from_seconds(seconds.saturating_add(offset), nanos as u32)?;
        (self.date, self.time) = (Some(local.date), Some(local.time));
        Ok(())
    }

    fn resolve_time(&mut self) -> Result<()> {
        if let Some(hour) = self.take(Field::ClockHourOfDay) {
            self.set(Field::HourOfDay, hour % 24);
        }
        if let Some(hour) = self.take(Field::ClockHourOfAmPm) {
            self.set(Field::HourOfAmPm, hour % 12);
        }
        if let (Some(half), Some(hour)) = (self.get(Field::AmPmOfDay), self.get(Field::HourOfAmPm)) {
            self.take(Field::AmPmOfDay);
            self.take(Field::HourOfAmPm);
            self.set(Field::HourOfDay, half * 12 + hour);
        }
        if let Some(nanos) = self.take(Field::NanoOfDay) {
            self.time = Some(Time(nanos));
            return Ok(());
        }
        if let Some(millis) = self.take(Field::MilliOfDay) {
            self.time = Some(Time(millis * 1_000_000));
            return Ok(());
        }
        let parts = [Field::HourOfDay, Field::MinuteOfHour, Field::SecondOfMinute, Field::NanoOfSecond];
        let found = parts.map(|f| self.get(f));
        // Each part needs the larger ones; the smaller ones may be missing.
        let missing = found.iter().position(Option::is_none).unwrap_or(4);
        if missing > 0 && found[missing..].iter().all(Option::is_none) {
            let [hour, minute, second, nano] = found.map(|v| v.unwrap_or(0));
            self.time = Some(Time::new(hour, minute, second, nano)?);
            self.take_all(&parts);
        }
        Ok(())
    }

    fn take_all(&mut self, fields: &[Field]) {
        fields.iter().for_each(|field| {
            self.take(*field);
        });
    }

    fn resolve_date(&mut self) -> Result<()> {
        if let Some(year) = self.get(Field::YearOfEra) {
            let era = self.get(Field::Era).unwrap_or(1);
            self.take(Field::YearOfEra);
            self.take(Field::Era);
            self.set(Field::Year, if era == 1 { year } else { 1 - year });
        }
        let (year, month, day) =
            (self.get(Field::Year), self.get(Field::MonthOfYear), self.get(Field::DayOfMonth));
        let week = (self.get(Field::WeekBasedYear), self.get(Field::WeekOfWeekBasedYear));
        let date = if let Some(day) = self.take(Field::EpochDay) {
            Date::from_epoch_day(day)?
        } else if let (Some(year), Some(month), Some(day)) = (year, month, day) {
            // A day after the end of its month is its last day, up to the 31st.
            let last = Date::new(year, month, 1)?.length_of_month();
            self.take_all(&[Field::Year, Field::MonthOfYear, Field::DayOfMonth]);
            Date::new(
                year,
                month,
                if month == 2 && day > 29 { day.min(last) } else { day.min(last.max(29)) },
            )?
        } else if let (Some(year), Some(day)) = (year, self.get(Field::DayOfYear)) {
            self.take(Field::Year);
            self.take(Field::DayOfYear);
            Date::from_year_day(year, day)?
        } else if let ((Some(year), Some(week)), Some(weekday)) = (week, self.get(Field::DayOfWeek)) {
            let fourth = Date::new(year, 1, 4)?;
            fourth.plus_days((week - 1) * 7 + weekday - fourth.weekday())?
        } else {
            return Ok(());
        };
        if let Some(weekday) = self.take(Field::DayOfWeek)
            && weekday != date.weekday()
        {
            return Err(crate::error::date_time(format!(
                "Conflict found: Field DayOfWeek {} differs from DayOfWeek {weekday} derived from {date}",
                date.weekday()
            )));
        }
        self.date = Some(date);
        Ok(())
    }
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    ignore_case: bool,
    /// The farthest a failure got, which is what messages point at.
    failed: usize,
    into: Parsed,
}

fn unreadable(text: &str, why: String) -> Thrown {
    let shown: String = if text.chars().count() > 64 {
        text.chars().take(64).chain("...".chars()).collect()
    } else {
        text.to_string()
    };
    date_time_parse(format!("Text '{shown}' could not be parsed{why}"))
}

impl Formatter {
    pub fn parse(&self, text: &str) -> Result<Temporal> {
        let mut reader =
            Reader { text, at: 0, ignore_case: self.ignore_case, failed: 0, into: Parsed::default() };
        crate::meter::work(text.len());
        if !reader.all(&self.items) {
            return Err(unreadable(text, format!(" at index {}", reader.failed)));
        }
        if reader.at < text.len() {
            return Err(unreadable(text, format!(", unparsed text found at index {}", reader.at)));
        }
        let mut parsed = reader.into;
        if parsed.zone.is_none() {
            parsed.zone = self.zone.clone();
        }
        parsed.resolve().map_err(|e| {
            unreadable(text, format!(": {}", e.message.as_deref().unwrap_or_default())).because(&e)
        })?;
        Ok(Temporal::Parsed(Box::new(parsed)))
    }

    /// Reads a class such as `LocalDate`.
    pub fn parse_as(&self, text: &str, class: ClassId) -> Result<Temporal> {
        let parsed = self.parse(text)?;
        parsed.to_class(class).map_err(|e| {
            unreadable(text, format!(": {}", e.message.as_deref().unwrap_or_default())).because(&e)
        })
    }
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn fail(&mut self) -> bool {
        self.failed = self.at;
        false
    }

    fn all(&mut self, items: &[Item]) -> bool {
        (0..items.len()).all(|i| {
            // Numbers without anything between them share out the digits.
            let after = items[i + 1..].iter().map_while(|item| match item {
                Item::Number { min, max, .. } if min == max => Some(*min),
                Item::Reduced(_) => Some(2),
                Item::Fraction { min, max, point: false } if min == max => Some(*min),
                _ => None,
            });
            self.item(&items[i], after.sum())
        })
    }

    fn item(&mut self, item: &Item, reserved: usize) -> bool {
        match item {
            Item::Literal(text) => {
                let found = self.rest().get(..text.len());
                let same = |t: &str| t == text || (self.ignore_case && t.eq_ignore_ascii_case(text));
                if !found.is_some_and(same) {
                    return self.fail();
                }
                self.at += text.len();
                true
            }
            Item::Number { field, min, max } => self.number(*field, *min, *max, reserved),
            Item::Reduced(field) => match self.digits(2, 2) {
                Some(value) => self.store(*field, 2000 + value, 2),
                None => self.fail(),
            },
            Item::Fraction { min, max, point } => self.fraction(*min, *max, *point),
            Item::Name(field, style) => self.name(*field, *style),
            Item::Offset { parts, zero } => self.offset(*parts, zero),
            Item::LocalizedOffset(_) => {
                if !self.rest().starts_with("GMT") {
                    return self.fail();
                }
                self.at += 3;
                let len = self.rest().bytes().take_while(|b| b"+-:0123456789".contains(b)).count();
                match read_offset(&self.rest()[..len]) {
                    Ok(offset) => self.store(Field::OffsetSeconds, offset as i64, len),
                    Err(_) if len == 0 => self.store(Field::OffsetSeconds, 0, 0),
                    Err(_) => self.fail(),
                }
            }
            Item::ZoneId | Item::ZoneName(_) => self.zone(),
            Item::Optional(items) => {
                let (at, into) = (self.at, self.into.clone());
                if !self.all(items) {
                    (self.at, self.into) = (at, into);
                }
                true
            }
            Item::Instant => self.instant(),
            Item::Pad(_, inner) => {
                self.at += self.rest().bytes().take_while(|b| *b == b' ').count();
                self.item(inner, reserved)
            }
        }
    }

    fn store(&mut self, field: Field, value: i64, len: usize) -> bool {
        if !self.into.set(field, value) {
            return self.fail();
        }
        self.at += len;
        true
    }

    /// Reads a number without moving on.
    fn digits(&self, min: usize, max: usize) -> Option<i64> {
        let digits = self.rest().bytes().take(max).take_while(u8::is_ascii_digit).count();
        (digits >= min).then(|| self.rest()[..digits].parse().ok())?
    }

    fn number(&mut self, field: Field, min: usize, max: usize, reserved: usize) -> bool {
        let signed = matches!(field, Field::Year | Field::WeekBasedYear | Field::YearOfEra);
        let sign = self.rest().bytes().next().filter(|b| signed && matches!(b, b'+' | b'-'));
        let start = self.at;
        self.at += usize::from(sign.is_some());
        let there = self.rest().bytes().take_while(u8::is_ascii_digit).count();
        let len = if min == max { min } else { there.saturating_sub(reserved).clamp(min, max.min(18)) };
        // More than the usual digits need a sign, and the other way round.
        let exceeds = min >= 4 && max > min;
        if there < len || (exceeds && (len > min) != (sign == Some(b'+')) && sign != Some(b'-')) {
            self.at = start;
            return self.fail();
        }
        match self.rest()[..len].parse::<i64>() {
            Ok(value) => {
                let value = if sign == Some(b'-') { -value } else { value };
                self.store(field, value, len)
            }
            Err(_) => self.fail(),
        }
    }

    fn fraction(&mut self, min: usize, max: usize, point: bool) -> bool {
        if point {
            if !self.rest().starts_with('.') {
                return min == 0 || self.fail();
            }
            self.at += 1;
        }
        let len = self.rest().bytes().take(max).take_while(u8::is_ascii_digit).count();
        if len < min.max(usize::from(point)) {
            return self.fail();
        }
        let digits = format!("{:0<9}", &self.rest()[..len]);
        self.store(Field::NanoOfSecond, digits.parse().unwrap_or(0), len)
    }

    fn name(&mut self, field: Field, style: Style) -> bool {
        match names::find(field, self.rest(), style, self.ignore_case) {
            Some((value, len)) => self.store(field, value, len),
            None => self.fail(),
        }
    }

    fn offset(&mut self, parts: OffsetStyle, zero: &str) -> bool {
        let rest = self.rest();
        if rest.get(..zero.len()).is_some_and(|t| t.eq_ignore_ascii_case(zero)) {
            return self.store(Field::OffsetSeconds, 0, zero.len());
        }
        let gap = usize::from(parts.colon);
        let minutes = 5 + gap;
        let lengths = [parts.seconds.then_some(minutes + 2 + gap), Some(minutes), parts.short.then_some(3)];
        for len in lengths.into_iter().flatten() {
            let Some(text) = rest.get(..len).filter(|t| t.starts_with(['+', '-'])) else { continue };
            let fits = text.bytes().skip(1).enumerate().all(|(i, b)| match parts.colon && i % 3 == 2 {
                true => b == b':',
                false => b.is_ascii_digit(),
            });
            if let (true, Ok(offset)) = (fits, read_offset(text)) {
                return self.store(Field::OffsetSeconds, offset as i64, len);
            }
        }
        self.fail()
    }

    fn zone(&mut self) -> bool {
        let len =
            self.rest().bytes().take_while(|b| b.is_ascii_alphanumeric() || b"/._~+-:".contains(b)).count();
        // The longest text that is a zone counts.
        for len in (1..=len.min(40)).rev() {
            if let Ok(zone) = Zone::named(&self.rest()[..len]) {
                self.into.zone = Some(zone);
                self.at += len;
                return true;
            }
        }
        self.fail()
    }

    /// `2024-02-29T10:15:30.123Z`, or with an offset.
    fn instant(&mut self) -> bool {
        let Some(local) = Formatter::constant("ISO_LOCAL_DATE_TIME") else { return false };
        if !self.all(&local.items)
            || !self.offset(OffsetStyle { colon: true, short: true, seconds: true }, "Z")
        {
            return false;
        }
        true
    }
}

/// Reads two amounts of time, `P1Y2M3D` and `PT1H2M3.5S`.
pub(crate) mod amounts {
    use super::*;

    fn invalid(kind: &str, text: &str) -> Thrown {
        let _ = text;
        date_time_parse(format!("Text cannot be parsed to a {kind}"))
    }

    /// Splits `3H` into the number and the letter.
    fn part<'a>(text: &mut &'a str) -> Option<(&'a str, u8)> {
        let len = text.bytes().take_while(|b| b.is_ascii_digit() || b"+-.".contains(b)).count();
        let letter = *text.as_bytes().get(len)?;
        let number = &text[..len];
        *text = text.get(len + 1..)?;
        Some((number, letter.to_ascii_uppercase()))
    }

    fn signed(text: &str) -> Option<(i64, &str)> {
        let (sign, rest) = match text.as_bytes().first()? {
            b'-' => (-1, &text[1..]),
            b'+' => (1, &text[1..]),
            _ => (1, text),
        };
        rest.get(..1).filter(|c| c.eq_ignore_ascii_case("P"))?;
        Some((sign, &rest[1..]))
    }

    /// Nanoseconds.
    pub(crate) fn duration(text: &str) -> Result<i128> {
        read_duration(text).ok_or_else(|| invalid("Duration", text))
    }

    fn read_duration(text: &str) -> Option<i128> {
        let (sign, mut rest) = signed(text)?;
        let mut total = 0i128;
        let mut in_time = false;
        let mut last = 0;
        if rest.is_empty() {
            return None;
        }
        while !rest.is_empty() {
            if !in_time && rest.get(..1).is_some_and(|c| c.eq_ignore_ascii_case("T")) {
                in_time = true;
                rest = &rest[1..];
                if rest.is_empty() {
                    return None;
                }
                continue;
            }
            let (number, letter) = part(&mut rest)?;
            let (rank, seconds) = match (in_time, letter) {
                (false, b'D') => (1, 86_400),
                (true, b'H') => (2, 3_600),
                (true, b'M') => (3, 60),
                (true, b'S') => (4, 1),
                _ => return None,
            };
            if rank <= last {
                return None;
            }
            last = rank;
            let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
            if fraction.len() > 9 || (rank != 4 && number.contains('.')) {
                return None;
            }
            let value: i64 = whole.parse().ok()?;
            let nanos: i128 = format!("{fraction:0<9}").parse().ok()?;
            total += value as i128 * seconds * 1_000_000_000;
            total += if whole.starts_with('-') { -nanos } else { nanos };
        }
        Some(total * sign as i128)
    }

    /// Years, months and days.
    pub(crate) fn period(text: &str) -> Result<[i32; 3]> {
        read_period(text).ok_or_else(|| invalid("Period", text))
    }

    fn read_period(text: &str) -> Option<[i32; 3]> {
        let (sign, mut rest) = signed(text)?;
        let mut parts = [0i64; 3];
        let mut last = 0;
        if rest.is_empty() {
            return None;
        }
        while !rest.is_empty() {
            let (number, letter) = part(&mut rest)?;
            let (rank, at, factor) = match letter {
                b'Y' => (1, 0, 1),
                b'M' => (2, 1, 1),
                b'W' => (3, 2, 7),
                b'D' => (4, 2, 1),
                _ => return None,
            };
            if rank <= last {
                return None;
            }
            last = rank;
            parts[at] += number.parse::<i32>().ok()? as i64 * factor * sign;
        }
        let [years, months, days] = parts.map(|p| i32::try_from(p).ok());
        Some([years?, months?, days?])
    }
}

/// `2024`, `2024-05-06`, `2024-05-06T07:08:09.123+01:00` and everything in
/// between. Without an offset it is a time in UTC.
pub(crate) fn optional_time(text: &str) -> Option<Instant> {
    let (date, time) = text.split_once('T').map_or((text, None), |(date, time)| (date, Some(time)));
    let number = |text: &str, len: usize| -> Option<i64> {
        (text.len() == len && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
    };
    let mut parts = date.split('-');
    let year = number(parts.next()?, 4)?;
    let mut two = |default: i64| parts.next().map_or(Some(default), |part| number(part, 2));
    let (month, day) = (two(1)?, two(1)?);
    if parts.next().is_some() || (time.is_some() && date.len() != 10) {
        return None;
    }
    let date = Date::new(year, month, day).ok()?;
    let (clock, offset) = match time {
        None => ("", 0),
        Some(time) => match time.find(['Z', '+', '-']) {
            None => (time, 0),
            Some(at) if &time[at..] == "Z" => (&time[..at], 0),
            Some(at) => (&time[..at], crate::time::zone::read_offset(&time[at..]).ok()?),
        },
    };
    let (clock, fraction) = clock.split_once(['.', ',']).unwrap_or((clock, ""));
    let mut parts = clock.split(':').filter(|part| !part.is_empty());
    let mut two = || parts.next().map_or(Some(0), |part| number(part, 2));
    let (hour, minute, second) = (two()?, two()?, two()?);
    let nano = match fraction.len() {
        0 => 0,
        1..=9 => number(fraction, fraction.len())? * 10i64.pow(9 - fraction.len() as u32),
        _ => return None,
    };
    let time = crate::time::calendar::Time::new(hour, minute, second, nano).ok()?;
    let local = crate::time::calendar::DateTime { date, time };
    Instant::new(local.seconds() - offset as i64, nano).ok()
}

/// `LocalDate.of(...)` and others check values one by one.
pub(crate) fn year_month(year: i64, month: i64) -> Result<Temporal> {
    within("Year", year, -999_999_999, 999_999_999)?;
    within("MonthOfYear", month, 1, 12)?;
    Ok(Temporal::YearMonth(year as i32, month as u8))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types;

    fn read(pattern: &str, text: &str, class: ClassId) -> Result<String> {
        let formatter = Formatter::constant(pattern).map_or_else(|| Formatter::pattern(pattern), Ok)?;
        crate::value::Value::obj(formatter.parse_as(text, class)?).to_text()
    }

    #[test]
    fn iso_and_patterns() {
        let zoned = types::ZONED_DATE_TIME;
        assert_eq!(
            read("ISO_ZONED_DATE_TIME", "2024-02-29T10:20:30.5+01:00[Europe/Paris]", zoned).unwrap(),
            "2024-02-29T10:20:30.500+01:00[Europe/Paris]"
        );
        assert_eq!(read("yyyyMMddHHmm", "202402291020", types::LOCAL_DATE_TIME).unwrap(), "2024-02-29T10:20");
        assert_eq!(read("d MMM yy", "5 Mar 24", types::LOCAL_DATE).unwrap(), "2024-03-05");
        assert_eq!(read("hh:mm a", "03:15 PM", types::LOCAL_TIME).unwrap(), "15:15");
    }

    #[test]
    fn messages_say_where() {
        let error = |pattern, text| read(pattern, text, types::LOCAL_DATE).unwrap_err().message.unwrap();
        assert_eq!(error("ISO_LOCAL_DATE", "2024-xx-01"), "Text '2024-xx-01' could not be parsed at index 5");
        assert!(error("yyyy-MM-dd", "2024-02-29 10").contains("unparsed text found at index 10"));
    }

    #[test]
    fn amounts() {
        assert_eq!(super::amounts::duration("PT1H30M5.5S").unwrap(), 5_405_500_000_000);
        assert_eq!(super::amounts::duration("-P1DT-3H").unwrap(), -75_600_000_000_000);
        assert_eq!(super::amounts::period("P1Y2M3W4D").unwrap(), [1, 2, 25]);
        for text in ["", "P", "PT", "P1H", "1D", "PT5M1H", "Pé"] {
            assert!(super::amounts::duration(text).is_err(), "{text}");
        }
    }
}
