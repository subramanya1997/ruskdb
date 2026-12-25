//! Date formats: one or more patterns, tried in turn.

use crate::civil::ISO_WEEKS;
use crate::iso::{Iso, Part, Zone};
use crate::named::{self, Read};
use crate::parse;
use crate::pattern::{self, Item};
use crate::print::{self, Shown};
use crate::resolve::{Overflow, PATTERN_WEEKS, Refusal, Rules, Traits, resolve, resolve_in};
use crate::zone::TimeZone;
use crate::{DateError, epoch};

/// In which language names of months and days are read and written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Locale {
    /// What the formats of a mapping use.
    #[default]
    English,
    /// What the `format` of a range query uses: months and days have only
    /// their short names, and the eras are `BCE` and `CE`.
    Root,
}

/// A format like `strict_date_optional_time||epoch_millis`. A text is read
/// with the first pattern it fits, and the first one writes.
#[derive(Debug, Clone)]
pub struct DateFormat {
    pattern: String,
    readers: Vec<Reader>,
    writer: Writer,
    locale: Locale,
}

fn has(items: &[Item], says: &dyn Fn(&Item) -> bool) -> bool {
    items.iter().any(|item| match item {
        Item::Optional(items) => has(items, says),
        Item::Either(items) => has(&items[..], says),
        Item::Padded { item, .. } => has(std::slice::from_ref(item), says),
        item => says(item),
    })
}

#[derive(Debug, Clone)]
enum Reader {
    Iso(Iso),
    EpochMillis,
    EpochSecond,
    Pattern { items: Vec<Item>, traits: Traits, rules: Rules, any_case: bool },
}

#[derive(Debug, Clone)]
enum Writer {
    EpochMillis,
    EpochSecond,
    Pattern { items: Vec<Item>, rules: Rules },
}

impl DateFormat {
    /// Compiles a format: named ones and custom patterns, joined by `||`.
    pub fn parse_pattern(pattern: &str) -> Result<DateFormat, DateError> {
        if !pattern.is_empty() && pattern.split("||").any(str::is_empty) {
            let text = format!("Cannot have empty element in multi date format pattern: {pattern}");
            return Err(DateError::new(text));
        }
        let mut readers = Vec::new();
        let mut writer = None;
        for part in pattern.split("||") {
            let (reader, its_writer) = compile(part.trim())?;
            readers.push(reader);
            writer.get_or_insert(its_writer);
        }
        let writer = writer.unwrap_or(Writer::EpochMillis);
        Ok(DateFormat { pattern: pattern.to_owned(), readers, writer, locale: Locale::default() })
    }

    pub fn with_locale(self, locale: Locale) -> DateFormat {
        DateFormat { locale, ..self }
    }

    /// The format as it was written.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Whether it reads names of months, days or parts of the day, which
    /// depend on the language.
    pub fn says_names(&self) -> bool {
        let says = |item: &Item| matches!(item, Item::Text { .. } | Item::DayPeriod(_));
        self.readers.iter().any(|reader| matches!(reader, Reader::Pattern { items, .. } if has(items, &says)))
    }

    /// Whether it writes full names of time zones.
    pub fn writes_zone_names(&self) -> bool {
        let says = |item: &Item| matches!(item, Item::ZoneName { full: true, .. });
        matches!(&self.writer, Writer::Pattern { items, .. } if has(items, &says))
    }

    /// The moment `text` stands for, in nanoseconds since the epoch. If the
    /// text names no time zone, it is in `zone`, or else in UTC. Parts it
    /// leaves out are the first ones possible: `2024-02` is the start of
    /// that month.
    ///
    /// A number in JSON is read from its text too: `1700000000123.5` fits
    /// `epoch_millis`, and `2024` is a year if a format before it says so.
    #[inline]
    pub fn parse(&self, text: &str, zone: Option<&TimeZone>) -> Result<i128, DateError> {
        self.read(text, zone, false)
    }

    /// Like `parse`, but the parts of the time that `text` leaves out are
    /// the last ones possible. This is what the upper end of a range
    /// means, if it is included, and the lower end if it is not.
    pub fn parse_last(&self, text: &str, zone: Option<&TimeZone>) -> Result<i128, DateError> {
        self.read(text, zone, true)
    }

    #[inline]
    pub(crate) fn read(
        &self,
        text: &str,
        zone: Option<&TimeZone>,
        round_up: bool,
    ) -> Result<i128, DateError> {
        self.first_fit(text, |reader| reader.read(text, zone, round_up, self.locale))
    }

    /// Like `parse`, but a text that says nothing of the year is of `year`.
    /// Of such a text only the month, the day and the time count: it is in
    /// `zone`, whatever it says itself, and the 30th of February is the
    /// last day of the month.
    pub fn parse_in(&self, text: &str, zone: Option<&TimeZone>, year: i64) -> Result<i128, DateError> {
        self.first_fit(text, |reader| match reader {
            Reader::Pattern { items, rules, any_case, .. } => {
                let fields = parse::parse(items, text, self.locale, *any_case).ok_or(Refusal::Mismatch)?;
                let local = match fields.has_year() {
                    true => resolve(fields, *rules, None),
                    false => resolve_in(year, fields, *rules),
                };
                local.map(|local| local.instant(zone))
            }
            other => other.read(text, zone, false, self.locale),
        })
    }

    #[inline]
    fn first_fit(
        &self,
        text: &str,
        read: impl Fn(&Reader) -> Result<i128, Refusal>,
    ) -> Result<i128, DateError> {
        if text.is_empty() {
            return Err(DateError::new("cannot parse empty datetime"));
        }
        for reader in &self.readers {
            match read(reader) {
                Ok(nanos) => return Ok(nanos),
                Err(Refusal::Mismatch) => {}
                Err(Refusal::Invalid(reason)) => return Err(DateError::new(reason)),
            }
        }
        Err(self.mismatch(text))
    }

    #[cold]
    fn mismatch(&self, text: &str) -> DateError {
        DateError::new(format!("failed to parse date field [{text}] with format [{}]", self.pattern))
    }

    /// Writes a moment as `zone` has it, or else UTC.
    pub fn format(&self, nanos: i128, zone: Option<&TimeZone>) -> Result<String, DateError> {
        let mut out = String::new();
        self.write(nanos, zone, &mut out).ok_or_else(|| {
            let millis = nanos.div_euclid(1_000_000);
            let pattern = &self.pattern;
            DateError::new(format!("Failed formatting value [{millis}] as date with pattern [{pattern}]"))
        })?;
        Ok(out)
    }

    fn write(&self, nanos: i128, zone: Option<&TimeZone>, out: &mut String) -> Option<()> {
        let (items, rules) = match &self.writer {
            Writer::Pattern { items, rules } => (items, rules),
            Writer::EpochMillis => {
                epoch::write(nanos, epoch::MILLIS, out);
                return Some(());
            }
            Writer::EpochSecond => {
                epoch::write(nanos, epoch::SECONDS, out);
                return Some(());
            }
        };
        let (seconds, nano) = epoch::split(nanos)?;
        let utc = TimeZone::UTC;
        let zone = zone.unwrap_or(&utc);
        let offset = zone.offset_at(seconds);
        let (days, second) = print::local(seconds, offset);
        let locale = self.locale;
        let shown = Shown { days, second, nano, offset, zone, seconds, weeks: rules.weeks, locale };
        print::print(items, &shown, out)
    }
}

/// How one pattern of a format reads and writes.
fn compile(pattern: &str) -> Result<(Reader, Writer), DateError> {
    match pattern {
        "" => return Err(DateError::new("No date pattern provided")),
        "epoch_millis" => return Ok((Reader::EpochMillis, Writer::EpochMillis)),
        "epoch_second" => return Ok((Reader::EpochSecond, Writer::EpochSecond)),
        _ => {}
    }
    let invalid = |reason: String| DateError::new(format!("Invalid format: [{pattern}]: {reason}"));
    let Some(named) = named::find(pattern) else {
        let rules = Rules { weeks: PATTERN_WEEKS, overflow: Overflow::Refuse };
        let items = pattern::compile(pattern, false).map_err(invalid)?;
        let day = Iso::new(Part::Day, Part::Day, Zone::None);
        let reader = match pattern {
            // Elasticsearch reads these two like ISO dates, which makes a
            // difference for years before the first.
            "yyyy-MM-dd" => Reader::Iso(day),
            "yyyy-MM-dd HH:mm:ss" => {
                let second = Part::Second;
                Reader::Iso(Iso { from: second, to: second, whole_time: true, separator: b' ', ..day })
            }
            _ => Reader::pattern(items.clone(), rules, false),
        };
        return Ok((reader, Writer::Pattern { items, rules }));
    };
    let rules = Rules { weeks: ISO_WEEKS, overflow: Overflow::Refuse };
    let compile = |pattern| pattern::compile(pattern, true).map_err(invalid);
    let reader = match named.read {
        Read::Iso(iso) => Reader::Iso(iso),
        Read::Pattern(read, overflow) => Reader::pattern(compile(read)?, Rules { overflow, ..rules }, false),
        Read::AnyCase(read) => Reader::pattern(compile(read)?, rules, true),
    };
    Ok((reader, Writer::Pattern { items: compile(named.print)?, rules }))
}

impl Reader {
    fn pattern(items: Vec<Item>, rules: Rules, any_case: bool) -> Reader {
        Reader::Pattern { traits: Traits::of(&items), items, rules, any_case }
    }

    #[inline]
    fn read(
        &self,
        text: &str,
        zone: Option<&TimeZone>,
        round_up: bool,
        locale: Locale,
    ) -> Result<i128, Refusal> {
        match self {
            Reader::Iso(iso) => {
                if !round_up && let Some(nanos) = iso.whole(text) {
                    return Ok(nanos);
                }
                iso.parse(text, round_up).map(|local| local.instant(zone))
            }
            Reader::EpochMillis => epoch::read(text, epoch::MILLIS, round_up).ok_or(Refusal::Mismatch),
            Reader::EpochSecond => epoch::read(text, epoch::SECONDS, round_up).ok_or(Refusal::Mismatch),
            Reader::Pattern { items, traits, rules, any_case } => {
                let fields = parse::parse(items, text, locale, *any_case).ok_or(Refusal::Mismatch)?;
                resolve(fields, *rules, round_up.then_some(*traits)).map(|local| local.instant(zone))
            }
        }
    }
}
