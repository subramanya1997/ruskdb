//! `date` and `date_index_name`.

use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use moka::sync::Cache;
use ruskdb_common::Problem;
use ruskdb_dates::{DateFormat, Locale, TimeZone};

use super::{Made, Processor};
use crate::config::{Options, wrapped_illegal, wrong};
use crate::document::Document;
use crate::error::{Result, illegal, not_a_number};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::Text;
use crate::value::Value;

const ISO: &str = "yyyy-MM-dd'T'HH:mm:ss.SSSXXX";
const NANOS: i128 = 1_000_000_000;

/// How dates in a field are written.
#[derive(Debug, Clone)]
enum Format {
    /// Seconds, possibly with a fraction.
    Unix,
    UnixMillis,
    /// Seconds and nanoseconds in hexadecimal digits, by atomic clocks.
    Tai64n,
    Pattern(Result<Box<Pattern>, Problem>),
}

#[derive(Debug, Clone)]
struct Pattern {
    format: DateFormat,
    /// The same with a year before it, if it has none, and with what else is
    /// missing of the first of January. Elasticsearch takes such dates to be
    /// of this year.
    completed: Option<(DateFormat, &'static str)>,
}

/// Which year it is, and when it was looked up.
fn this_year(zone: &TimeZone) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_nanos() as i128);
    static YEAR: LazyLock<Option<DateFormat>> = LazyLock::new(|| DateFormat::parse_pattern("uuuu").ok());
    YEAR.as_ref().and_then(|year| year.format(now, Some(zone)).ok()).unwrap_or_else(|| "1970".into())
}

/// What is wrong with a pattern, twice over as Elasticsearch has it.
fn invalid_format(pattern: &str, why: impl std::fmt::Display) -> Problem {
    let why = why.to_string();
    let inner = why.strip_prefix(&format!("Invalid format: [{pattern}]: ")).unwrap_or(&why).to_string();
    illegal(format!("Invalid format: [{pattern}]: {inner}")).because(illegal(inner))
}

fn compile(pattern: &str) -> Result<DateFormat, Problem> {
    DateFormat::parse_pattern(pattern).map_err(|why| invalid_format(pattern, why))
}

impl Format {
    fn new(name: &str) -> Format {
        match name {
            "UNIX" => Format::Unix,
            "UNIX_MS" => Format::UnixMillis,
            "TAI64N" => Format::Tai64n,
            "ISO8601" => Format::pattern("iso8601"),
            other => Format::pattern(other),
        }
    }

    fn pattern(pattern: &str) -> Format {
        let compiled = compile(pattern).map(|format| {
            let (before, missing) = match format.says_date() {
                [true, ..] => ("", ""),
                [_, true, true] => ("uuuu ", " "),
                [_, false, true] => ("uuuu MM ", " 01 "),
                [_, true, false] => ("uuuu dd ", " 01 "),
                [_, false, false] => ("uuuu MM dd ", " 01 01 "),
            };
            let parts = pattern.split("||").map(|part| format!("{before}{part}")).collect::<Vec<_>>();
            let completed = (!before.is_empty()).then(|| compile(&parts.join("||")).ok()).flatten();
            Box::new(Pattern { format, completed: completed.map(|format| (format, missing)) })
        });
        Format::Pattern(compiled)
    }

    /// The moment a text means, in nanoseconds.
    fn read(&self, text: &str, zone: &TimeZone, locale: &Language) -> Result<i128, Problem> {
        match self {
            Format::Unix => {
                let seconds: f64 = super::convert::decimal(text)?;
                if !seconds.is_finite() || seconds.abs() > 1e12 {
                    return Err(not_a_number(text));
                }
                Ok((seconds * 1000.0) as i128 * 1_000_000)
            }
            Format::UnixMillis => {
                let millis: i64 = text.parse().map_err(|_| not_a_number(text))?;
                Ok(i128::from(millis) * 1_000_000)
            }
            Format::Tai64n => {
                let digits = text.strip_prefix('@').unwrap_or(text);
                let part = |range| digits.get(range).and_then(|part| i64::from_str_radix(part, 16).ok());
                let base = part(1..16).ok_or_else(|| not_a_number(text))?;
                let nanos = part(16..24).ok_or_else(|| not_a_number(text))?;
                // Ten seconds stood between atomic clocks and the world when
                // both were first compared.
                Ok((i128::from(base) - 10) * NANOS + i128::from(nanos / 1_000_000 * 1_000_000))
            }
            Format::Pattern(compiled) => {
                let Pattern { format, completed } = &**compiled.as_ref().map_err(Clone::clone)?;
                locale.allows(format)?;
                let read = match completed {
                    Some((format, missing)) => {
                        format.parse(&format!("{}{missing}{text}", this_year(zone)), Some(zone))
                    }
                    None => format.parse(text, Some(zone)),
                };
                read.map_err(|_| {
                    let reason =
                        format!("failed to parse date field [{text}] with format [{}]", format.pattern());
                    Problem::bad("stackless_date_time_exception", reason)
                })
            }
        }
    }
}

/// Formats that had to be read from a template, for the next document.
static FORMATS: LazyLock<Cache<String, Arc<Format>>> = LazyLock::new(|| Cache::new(1000));

/// The language of names in dates. Only English ones are known here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Language(String);

impl Language {
    fn allows(&self, format: &DateFormat) -> Result<()> {
        let language = self.0.split(['-', '_']).next().unwrap_or_default();
        let is_english = language.is_empty() || language.eq_ignore_ascii_case("en") || self.0 == "ROOT";
        match is_english || !format.says_names() {
            true => Ok(()),
            false => Err(illegal(format!(
                "names of months and days in the locale [{}] are not supported yet, only English ones",
                self.0
            ))),
        }
    }
}

fn read_zone(id: &str) -> Result<TimeZone> {
    TimeZone::parse(id).map_err(|why| {
        let why = why.to_string();
        match why.starts_with("Unknown time-zone ID") {
            true => Problem::bad("zone_rules_exception", why),
            false => Problem::bad("date_time_exception", why),
        }
    })
}

/// A field with a date, and how to read it.
#[derive(Debug)]
struct Reader {
    field: Path,
    formats: Vec<Format>,
    zone: Option<Text>,
    /// The zone, if it is the same for all documents.
    fixed: Option<Result<TimeZone, Problem>>,
    locale: Option<Text>,
}

impl Reader {
    fn new(options: &mut Options, formats: Vec<String>) -> Result<Reader> {
        let field = Path::new(&options.text("field")?)?;
        let zone = options.template_if_any("timezone")?;
        let locale = options.template_if_any("locale")?;
        let formats: Vec<Format> = formats.iter().map(|format| Format::new(format)).collect();
        let fixed = match &zone {
            None => Some(Ok(TimeZone::UTC)),
            Some(Text::Plain(id)) => Some(read_zone(id)),
            Some(_) => None,
        };
        if let Some(Text::Plain(locale)) = &locale {
            let locale = Language(locale.clone());
            for format in &formats {
                if let Format::Pattern(Ok(pattern)) = format {
                    locale.allows(&pattern.format).map_err(|why| wrong("locale", why.reason))?;
                }
            }
        }
        Ok(Reader { field, formats, zone, fixed, locale })
    }

    /// The date in the field, with the time zone and language it was read
    /// with.
    fn read(&self, document: &Document) -> Result<(i128, TimeZone, Language)> {
        let text = document.get(&self.field)?.show();
        let failed = |why: Option<Problem>| {
            let problem = illegal(format!("unable to parse date [{text}]"));
            match why {
                Some(why) => problem.because(why),
                None => problem,
            }
        };
        let zone = match (&self.fixed, &self.zone) {
            (Some(zone), _) => zone.clone(),
            (None, Some(zone)) => read_zone(&zone.render(document)?),
            (None, None) => Ok(TimeZone::UTC),
        };
        let locale = self.locale.as_ref().map(|locale| locale.render(document)).transpose()?;
        let locale = Language(locale.unwrap_or_default());
        let mut wrong: Vec<Problem> = Vec::new();
        for format in &self.formats {
            let read = zone.clone().and_then(|zone| Ok((format.read(&text, &zone, &locale)?, zone)));
            match read {
                Ok((nanos, zone)) => return Ok((nanos, zone, locale)),
                Err(why) => wrong.push(why),
            }
        }
        let mut wrong = wrong.into_iter();
        let first = wrong.next();
        let others: Vec<_> = wrong.map(|why| serde_json::to_value(why).unwrap_or_default()).collect();
        Err(failed(first.map(|first| match others.is_empty() {
            true => first,
            false => first.with("suppressed", others),
        })))
    }
}

#[derive(Debug)]
struct Date {
    reader: Reader,
    target: Path,
    output: DateFormat,
}

pub fn date(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let target = options.text_if_any("target_field")?;
    let formats =
        options.texts("formats")?.ok_or_else(|| wrong("formats", "required property is missing"))?;
    let output = options.text_if_any("output_format")?;
    let output = output.as_deref().unwrap_or(ISO);
    let output = compile(output)
        .map_err(|why| wrapped_illegal(illegal(format!("invalid output format [{output}]")).because(why)))?;
    options.put("field", field);
    let reader = Reader::new(options, formats)?;
    let target = Path::new(target.as_deref().unwrap_or("@timestamp"))?;
    Ok(Box::new(Date { reader, target, output: output.with_locale(Locale::English) }))
}

impl Processor for Date {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let (nanos, zone, locale) = self.reader.read(document)?;
        locale.allows(&self.output)?;
        let text = self.output.format(nanos, Some(&zone)).map_err(|why| illegal(why.to_string()))?;
        document.set(&self.target, text)?;
        Ok(Flow::Next)
    }
}

/// Sends documents to an index for their day, month or whatever.
#[derive(Debug)]
struct DateIndexName {
    reader: Reader,
    prefix: Option<Text>,
    rounding: Text,
    format: Text,
}

pub fn date_index_name(options: &mut Options, _: &mut Making) -> Made {
    let formats = options.texts("date_formats")?;
    let formats = formats.unwrap_or_else(|| vec!["yyyy-MM-dd'T'HH:mm:ss.SSSXX".to_string()]);
    let reader = Reader::new(options, formats)?;
    let prefix = options.template_if_any("index_name_prefix")?;
    let rounding = options.template("date_rounding")?;
    let format = options.template_if_any("index_name_format")?;
    let format = format.unwrap_or_else(|| Text::Plain("yyyy-MM-dd".to_string()));
    Ok(Box::new(DateIndexName { reader, prefix, rounding, format }))
}

impl Processor for DateIndexName {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let (nanos, zone, locale) = self.reader.read(document)?;
        let pattern = self.format.render(document)?;
        let format = match FORMATS.get_with(pattern.clone(), || Arc::new(Format::pattern(&pattern))).as_ref()
        {
            Format::Pattern(compiled) => compiled.clone().map(|pattern| pattern.format)?,
            _ => return Err(illegal("no format for the name of an index").into()),
        };
        locale.allows(&format)?;
        let date = format.format(nanos, Some(&zone)).map_err(|why| illegal(why.to_string()))?;
        let prefix = self.prefix.as_ref().map(|prefix| prefix.render(document)).transpose()?;
        let rounding = self.rounding.render(document)?;
        let zone = self.reader.zone.as_ref().map(|zone| zone.render(document)).transpose()?;
        let zone = zone.as_deref().unwrap_or("UTC");
        let name = format!("<{}{{{date}||/{rounding}{{{pattern}|{zone}}}}}>", prefix.unwrap_or_default());
        document.set_meta("_index", Value::Str(name))?;
        Ok(Flow::Next)
    }
}
