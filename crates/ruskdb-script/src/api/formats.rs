//! `NumberFormat`, `DecimalFormat`, `SimpleDateFormat` and the classes of
//! dates that came before `java.time`.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;

use super::Builder;
use super::big::{self, Decimal, Rounding};
use super::misc::{Locale, compare_to};
use super::printf::grouped;
use super::time::{instant, now};
use super::zones::long_id;
use crate::error::{Result, illegal_argument, null_pointer, throw};
use crate::meter;
use crate::ops::wrong_class;
use crate::text::Out;
use crate::time::calendar::{Date as Day, DateTime, Instant, Time};
use crate::time::names::{self, Style};
use crate::time::zone::{Zone, read_offset};
use crate::time::{Field, Temporal};
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Value, hash_long};

pub(super) fn install(b: &mut Builder) {
    install_numbers(b);
    install_date(b);
    install_zone(b);
    install_date_format(b);
}

// Numbers.

/// What a pattern such as `#,##0.00;(#)` says.
#[derive(Debug, Clone, PartialEq)]
struct Shape {
    /// What stands around a number, and around a negative one.
    positive: (String, String),
    negative: (String, String),
    /// Powers of ten a number is multiplied by, for percent.
    shift: i64,
    whole: (usize, usize),
    fraction: (usize, usize),
    /// How many digits make a group; 0 for none.
    group: usize,
    grouping: bool,
    /// The digits an exponent has at least.
    exponent: Option<usize>,
    rounding: Rounding,
    separators: (char, char),
    pattern: String,
}

/// Java keeps no more digits than this.
const MOST_DIGITS: usize = 340;

impl Shape {
    fn read(pattern: &str, separators: (char, char)) -> Result<Shape> {
        let mut parts = split_quoted(pattern);
        let negative = if parts.len() > 1 { Some(parts.swap_remove(1)) } else { None };
        let first = parts.swap_remove(0);
        let (prefix, number, suffix) = affixes(&first);
        let shift = |text: &str| {
            if text.contains('%') {
                2
            } else if text.contains('\u{2030}') {
                3
            } else {
                0
            }
        };
        let (mantissa, exponent) = match number.split_once('E') {
            Some((mantissa, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => {
                (mantissa, Some(zeros.len()))
            }
            Some(_) => return Err(illegal_argument(format!("Malformed exponential pattern \"{pattern}\""))),
            None => (number.as_str(), None),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if fraction.contains('.') {
            return Err(illegal_argument(format!("Multiple decimal separators in pattern \"{pattern}\"")));
        }
        let digits: String = whole.chars().filter(|c| *c != ',').collect();
        let ordered = !digits.contains("0#") && !fraction.contains("#0") && !fraction.contains(',');
        if !ordered {
            return Err(illegal_argument(format!("Unexpected '0' in pattern \"{pattern}\"")));
        }
        let zeros = digits.bytes().filter(|b| *b == b'0').count();
        let group = whole.rfind(',').map_or(0, |at| whole.len() - at - 1);
        // `#.#` shows at least one digit, before or after the point.
        let least = if zeros == 0 && fraction.is_empty() && !digits.is_empty() { 1 } else { zeros };
        let quoted = |text: &str| text.replace('\'', "");
        let (prefix, suffix) = (quoted(&prefix), quoted(&suffix));
        let around = match negative {
            Some(text) => {
                let (before, _, after) = affixes(&text);
                (quoted(&before), quoted(&after))
            }
            None => (format!("-{prefix}"), suffix.clone()),
        };
        Ok(Shape {
            shift: shift(&prefix).max(shift(&suffix)),
            positive: (prefix, suffix),
            negative: around,
            whole: (least, if exponent.is_some() { digits.len() } else { MOST_DIGITS }),
            fraction: (fraction.bytes().filter(|b| *b == b'0').count(), fraction.len()),
            group,
            grouping: group > 0,
            exponent,
            rounding: Rounding::HalfEven,
            separators,
            pattern: pattern.to_string(),
        })
    }

    fn format(&self, value: &Value) -> Result<String> {
        let number = match value {
            Value::Double(v) if !v.is_finite() => return Ok(self.special(*v)),
            Value::Float(v) if !v.is_finite() => return Ok(self.special(*v as f64)),
            Value::Double(v) => Decimal::from_double(*v)?,
            Value::Float(v) => Decimal::from_double(*v as f64)?,
            _ => {
                let number = if value.is_number() { big::as_decimal(value) } else { None };
                number.ok_or_else(|| illegal_argument("Cannot format given Object as a Number"))?
            }
        };
        let negative = number.is_negative() || matches!(value, Value::Double(v) if v.is_sign_negative());
        let number = number.shifted(self.shift)?;
        let text = match self.exponent {
            Some(least) => self.scientific(&number, least)?,
            None => self.plain(&number.digits_after_rounding(self.fraction.1, self.rounding)?),
        };
        let (before, after) = if negative { &self.negative } else { &self.positive };
        Ok(format!("{before}{text}{after}"))
    }

    fn special(&self, value: f64) -> String {
        if value.is_nan() {
            return "NaN".to_string();
        }
        let (before, after) = if value < 0.0 { &self.negative } else { &self.positive };
        format!("{before}\u{221E}{after}")
    }

    /// Puts plain digits into shape.
    fn plain(&self, digits: &str) -> String {
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let whole = whole.trim_start_matches('0');
        let whole = &whole[whole.len().saturating_sub(self.whole.1)..];
        let mut whole = format!("{whole:0>0$}", self.whole.0);
        let fraction = self.fraction_of(fraction);
        if whole.is_empty() && fraction.is_empty() {
            whole.push('0');
        }
        if self.grouping && self.group == 3 {
            whole = grouped(&whole, self.separators.0);
        } else if self.grouping && self.group > 0 {
            let digits: Vec<char> = whole.chars().collect();
            let groups: Vec<String> =
                digits.rchunks(self.group).rev().map(|group| group.iter().collect()).collect();
            whole = groups.join(&self.separators.0.to_string());
        }
        whole + &fraction
    }

    /// The point and the digits after it, without zeros nobody asked for.
    fn fraction_of(&self, digits: &str) -> String {
        let least = self.fraction.0.min(digits.len());
        let kept = digits.trim_end_matches('0').len().max(least);
        if kept == 0 { String::new() } else { format!("{}{}", self.separators.1, &digits[..kept]) }
    }

    fn scientific(&self, number: &Decimal, least: usize) -> Result<String> {
        let (low, high) = (self.whole.0, self.whole.1);
        let places = self.fraction.1;
        let size = number.magnitude_after(400)?.unwrap_or(0);
        // With more places before the point than zeros, the exponent goes in steps.
        let (power, places) = if high > low && high > 1 {
            let power = size.div_euclid(high as i64) * high as i64;
            (power, (low + places).saturating_sub((size - power) as usize + 1))
        } else {
            (size + 1 - low.max(1) as i64, places)
        };
        let digits = number.shifted(-power)?.digits_after_rounding(places, self.rounding)?;
        let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
        let whole = whole.trim_start_matches('0');
        let sign = if power < 0 { "-" } else { "" };
        Ok(format!("{whole:0>0$}{1}E{sign}{2:0>least$}", low, self.fraction_of(fraction), power.abs()))
    }

    /// Reads the number a text begins with.
    fn parse(&self, text: &str) -> Option<Value> {
        let (negative, rest) = match text.strip_prefix(self.negative.0.as_str()) {
            Some(rest) if self.negative.0 != self.positive.0 && !self.negative.0.is_empty() => (true, rest),
            _ => (false, text.strip_prefix(self.positive.0.as_str())?),
        };
        let (mut digits, mut point, mut any) = (String::new(), false, false);
        for c in rest.chars() {
            match c {
                '0'..='9' => {
                    any = true;
                    digits.push(c);
                }
                c if c == self.separators.1 && !point => {
                    point = true;
                    digits.push('.');
                }
                c if c == self.separators.0 && self.grouping && !point => {}
                _ => break,
            }
        }
        if !any {
            return None;
        }
        let number =
            digits.parse::<f64>().ok()? / 10f64.powi(self.shift as i32) * if negative { -1.0 } else { 1.0 };
        let is_whole =
            number.fract() == 0.0 && number.abs() < i64::MAX as f64 && !(negative && number == 0.0);
        Some(if is_whole { Value::Long(number as i64) } else { Value::Double(number) })
    }
}

/// Splits a pattern at a `;` that is not quoted.
fn split_quoted(pattern: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quoted = false;
    for c in pattern.chars() {
        quoted ^= c == '\'';
        if c == ';' && !quoted {
            parts.push(String::new());
        } else if let Some(part) = parts.last_mut() {
            part.push(c);
        }
    }
    parts
}

/// What stands before and after the digits of a pattern.
fn affixes(pattern: &str) -> (String, String, String) {
    let mut quoted = false;
    let is_digit = |c: char| matches!(c, '0' | '#' | ',' | '.');
    let start = pattern.find(|c: char| {
        quoted ^= c == '\'';
        !quoted && is_digit(c)
    });
    let Some(start) = start else { return (pattern.to_string(), String::new(), String::new()) };
    let rest = &pattern[start..];
    let mut end = rest.find(|c: char| !is_digit(c)).unwrap_or(rest.len());
    if rest[end..].starts_with('E') {
        end += 1 + rest[end + 1..].bytes().take_while(|b| *b == b'0').count();
    }
    (pattern[..start].to_string(), rest[..end].to_string(), rest[end..].to_string())
}

struct NumberFormat {
    class: ClassId,
    shape: RefCell<Shape>,
}

impl Object for NumberFormat {
    fn class(&self) -> ClassId {
        self.class
    }
}

fn number_format(value: &Value) -> Result<&NumberFormat> {
    value.as_obj::<NumberFormat>().ok_or_else(|| wrong_class(value, ty::class(types::NUMBER_FORMATTER)))
}

/// A format of a locale: the first argument, if there is one.
fn of_locale(a: &[Value], pattern: &str, change: impl Fn(&mut Shape)) -> Result {
    let separators = match a.first() {
        Some(locale) => locale.as_obj::<Locale>().ok_or_else(|| null_pointer("inLocale"))?.separators(),
        None => (',', '.'),
    };
    let mut shape = Shape::read(pattern, separators)?;
    change(&mut shape);
    Ok(Value::obj(NumberFormat { class: types::DECIMAL_FORMAT, shape: RefCell::new(shape) }))
}

/// `DecimalFormatSymbols`, of which only the separators matter.
struct Symbols(Cell<(char, char)>);

impl Object for Symbols {
    fn class(&self) -> ClassId {
        types::DECIMAL_SYMBOLS
    }
}

fn symbols(value: &Value) -> Result<&Symbols> {
    value.as_obj::<Symbols>().ok_or_else(|| wrong_class(value, ty::class(types::DECIMAL_SYMBOLS)))
}

fn new_symbols(a: &[Value]) -> Result {
    let separators =
        a.first().and_then(|locale| locale.as_obj::<Locale>()).map_or((',', '.'), Locale::separators);
    Ok(Value::obj(Symbols(Cell::new(separators))))
}

fn decimal_format(a: &[Value]) -> Result {
    let pattern = a.first().map_or(Ok("#,##0.###"), Value::as_str)?;
    let separators = a.get(1).map_or(Ok((',', '.')), |given| symbols(given).map(|s| s.0.get()))?;
    let shape = Shape::read(pattern, separators)?;
    Ok(Value::obj(NumberFormat { class: types::DECIMAL_FORMAT, shape: RefCell::new(shape) }))
}

fn install_numbers(b: &mut Builder) {
    const PLAIN: &str = "#,##0.###";
    const PERCENT: &str = "#,##0%";
    fn digits(value: &Value) -> usize {
        usize::try_from(value.to_i32()).unwrap_or(0).min(MOST_DIGITS)
    }
    fn whole_only(shape: &mut Shape) {
        shape.fraction = (0, 0);
    }
    macro_rules! limits {
        ($members:expr, $($get:literal $set:literal $field:ident $own:tt $other:tt $keep:ident)*) => {
            $members$(
                .method(concat!("int ", $get, "()"), |_, a| {
                    Ok(Value::Int(number_format(&a[0])?.shape.borrow().$field.$own as i32))
                })
                .method(concat!("void ", $set, "(int)"), |_, a| {
                    let limits = &mut number_format(&a[0])?.shape.borrow_mut().$field;
                    limits.$own = digits(&a[1]);
                    limits.$other = limits.$other.$keep(limits.$own);
                    Ok(Value::Null)
                })
            )*
        };
    }
    limits! {
        b.class(types::NUMBER_FORMATTER),
        "getMaximumFractionDigits" "setMaximumFractionDigits" fraction 1 0 min
        "getMinimumFractionDigits" "setMinimumFractionDigits" fraction 0 1 max
        "getMaximumIntegerDigits" "setMaximumIntegerDigits" whole 1 0 min
        "getMinimumIntegerDigits" "setMinimumIntegerDigits" whole 0 1 max
    }
    .fixed("NumberFormat getInstance()", |_, a| of_locale(a, PLAIN, |_| {}))
    .fixed("NumberFormat getInstance(Locale)", |_, a| of_locale(a, PLAIN, |_| {}))
    .fixed("NumberFormat getNumberInstance()", |_, a| of_locale(a, PLAIN, |_| {}))
    .fixed("NumberFormat getNumberInstance(Locale)", |_, a| of_locale(a, PLAIN, |_| {}))
    .fixed("NumberFormat getIntegerInstance()", |_, a| of_locale(a, PLAIN, whole_only))
    .fixed("NumberFormat getIntegerInstance(Locale)", |_, a| of_locale(a, PLAIN, whole_only))
    .fixed("NumberFormat getPercentInstance()", |_, a| of_locale(a, PERCENT, |_| {}))
    .fixed("NumberFormat getPercentInstance(Locale)", |_, a| of_locale(a, PERCENT, |_| {}))
    .method("String format(Object)", |_, a| {
        let text = number_format(&a[0])?.shape.borrow().format(&a[1])?;
        meter::reserve(text.len())?;
        Ok(Value::str(text))
    })
    .method("RoundingMode getRoundingMode()", |_, a| {
        Ok(Value::obj(number_format(&a[0])?.shape.borrow().rounding))
    })
    .method("void setRoundingMode(RoundingMode)", |_, a| {
        number_format(&a[0])?.shape.borrow_mut().rounding = big::mode(&a[1])?;
        Ok(Value::Null)
    })
    .method("boolean isGroupingUsed()", |_, a| Ok(Value::Bool(number_format(&a[0])?.shape.borrow().grouping)))
    .method("void setGroupingUsed(boolean)", |_, a| {
        let shape = &mut *number_format(&a[0])?.shape.borrow_mut();
        shape.grouping = a[1].truth();
        Ok(Value::Null)
    })
    .method("Number parse(String)", |_, a| {
        let text = a[1].as_str()?;
        let found = number_format(&a[0])?.shape.borrow().parse(text);
        found.ok_or_else(|| throw(types::PARSE_EXCEPTION, format!("Unparseable number: \"{text}\"")))
    });
    b.class(types::DECIMAL_FORMAT)
        .create("()", |_, a| decimal_format(a))
        .create("(String)", |_, a| decimal_format(a))
        .create("(String, DecimalFormatSymbols)", |_, a| decimal_format(a))
        .method("void applyPattern(String)", |_, a| {
            let mut shape = number_format(&a[0])?.shape.borrow_mut();
            *shape = Shape::read(a[1].as_str()?, shape.separators)?;
            Ok(Value::Null)
        })
        .method("DecimalFormatSymbols getDecimalFormatSymbols()", |_, a| {
            Ok(Value::obj(Symbols(Cell::new(number_format(&a[0])?.shape.borrow().separators))))
        })
        .method("void setDecimalFormatSymbols(DecimalFormatSymbols)", |_, a| {
            number_format(&a[0])?.shape.borrow_mut().separators = symbols(&a[1])?.0.get();
            Ok(Value::Null)
        })
        .method("int getGroupingSize()", |_, a| {
            Ok(Value::Int(number_format(&a[0])?.shape.borrow().group as i32))
        })
        .method("void setGroupingSize(int)", |_, a| {
            number_format(&a[0])?.shape.borrow_mut().group = digits(&a[1]);
            Ok(Value::Null)
        })
        .method("String toPattern()", |_, a| {
            Ok(Value::str(number_format(&a[0])?.shape.borrow().pattern.as_str()))
        });
    b.class(types::DECIMAL_SYMBOLS)
        .create("()", |_, a| new_symbols(a))
        .create("(Locale)", |_, a| new_symbols(a))
        .fixed("DecimalFormatSymbols getInstance()", |_, a| new_symbols(a))
        .fixed("DecimalFormatSymbols getInstance(Locale)", |_, a| new_symbols(a))
        .method("char getGroupingSeparator()", |_, a| Ok(Value::Char(symbols(&a[0])?.0.get().0 as u16)))
        .method("char getDecimalSeparator()", |_, a| Ok(Value::Char(symbols(&a[0])?.0.get().1 as u16)))
        .method("void setGroupingSeparator(char)", |_, a| {
            let own = &symbols(&a[0])?.0;
            own.set((letter(&a[1]), own.get().1));
            Ok(Value::Null)
        })
        .method("void setDecimalSeparator(char)", |_, a| {
            let own = &symbols(&a[0])?.0;
            own.set((own.get().0, letter(&a[1])));
            Ok(Value::Null)
        });
}

fn letter(value: &Value) -> char {
    char::from_u32(value.to_i32() as u32).unwrap_or(char::REPLACEMENT_CHARACTER)
}

// Dates.

/// `java.util.Date`: milliseconds since 1970.
struct Date(Cell<i64>);

impl Object for Date {
    fn class(&self) -> ClassId {
        types::DATE
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let pattern = read_pattern("EEE MMM dd HH:mm:ss 'GMT' yyyy")?;
        out.push(&write_date(&pattern, self.0.get(), &Zone::UTC)?)
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Date>().is_some_and(|other| self.0 == other.0)
    }

    fn hash_code(&self) -> i32 {
        hash_long(self.0.get())
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        Some(self.0.get().cmp(&other.as_obj::<Date>()?.0.get()))
    }
}

fn date(value: &Value) -> Result<&Date> {
    match value.as_obj::<Date>() {
        Some(date) => Ok(date),
        None if value.is_null() => Err(null_pointer("date")),
        None => Err(wrong_class(value, ty::class(types::DATE))),
    }
}

/// The time a `Date` stands for.
pub(super) fn instant_of(value: &Value) -> Option<Instant> {
    millis_of(value).map(Instant::from_millis)
}

pub(crate) fn millis_of(value: &Value) -> Option<i64> {
    value.as_obj::<Date>().map(|date| date.0.get())
}

pub(crate) fn date_of(millis: i64) -> Value {
    Value::obj(Date(Cell::new(millis)))
}

fn new_date(millis: i64) -> Result {
    Ok(date_of(millis))
}

fn install_date(b: &mut Builder) {
    b.class(types::DATE)
        .create("()", |_, _| new_date(now().millis()?))
        .create("(long)", |_, a| new_date(a[0].to_i64()))
        .fixed("Date from(Instant)", |_, a| new_date(instant(&a[0])?.millis()?))
        .method("boolean after(Date)", |_, a| Ok(Value::Bool(date(&a[0])?.0 > date(&a[1])?.0)))
        .method("boolean before(Date)", |_, a| Ok(Value::Bool(date(&a[0])?.0 < date(&a[1])?.0)))
        .method("def clone()", |_, a| new_date(date(&a[0])?.0.get()))
        .method("int compareTo(Date)", compare_to)
        .method("long getTime()", |_, a| Ok(Value::Long(date(&a[0])?.0.get())))
        .method("void setTime(long)", |_, a| {
            date(&a[0])?.0.set(a[1].to_i64());
            Ok(Value::Null)
        });
}

/// `java.util.TimeZone`, which keeps the name it was asked for.
#[derive(Clone, PartialEq)]
struct TimeZone {
    zone: Zone,
    id: String,
}

impl Object for TimeZone {
    fn class(&self) -> ClassId {
        types::TIME_ZONE
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<TimeZone>() == Some(self)
    }
}

impl TimeZone {
    /// Unknown zones are GMT.
    fn named(id: &str) -> TimeZone {
        let known =
            if id.starts_with(['+', '-']) || id == "Z" { None } else { Zone::named(long_id(id)).ok() };
        match known {
            Some(zone) if id.starts_with("GMT") && id.len() > 3 => TimeZone { id: zone.id(), zone },
            Some(zone) => TimeZone { zone, id: id.to_string() },
            None => TimeZone { zone: Zone::UTC, id: "GMT".to_string() },
        }
    }
}

fn time_zone(value: &Value) -> Result<&TimeZone> {
    match value.as_obj::<TimeZone>() {
        Some(zone) => Ok(zone),
        None if value.is_null() => Err(null_pointer("zone")),
        None => Err(wrong_class(value, ty::class(types::TIME_ZONE))),
    }
}

fn install_zone(b: &mut Builder) {
    b.class(types::TIME_ZONE)
        .fixed("TimeZone getDefault()", |_, _| Ok(Value::obj(TimeZone::named("GMT"))))
        .fixed("TimeZone getTimeZone(String)", |_, a| Ok(Value::obj(TimeZone::named(a[0].as_str()?))))
        .method("String getID()", |_, a| Ok(Value::str(time_zone(&a[0])?.id.as_str())))
        .method("String getDisplayName()", |_, a| {
            let own = time_zone(&a[0])?;
            Ok(Value::str(names::zone(&own.zone.id(), Some(false)).unwrap_or(&own.id)))
        })
        .method("int getOffset(long)", |_, a| {
            let at = Instant::from_millis(a[1].to_i64());
            Ok(Value::Int(time_zone(&a[0])?.zone.offset_at(at) * 1000))
        })
        .method("int getRawOffset()", |_, a| {
            Ok(Value::Int(time_zone(&a[0])?.zone.standard_offset_at(now()) * 1000))
        })
        .method("int getDSTSavings()", |_, a| {
            Ok(Value::Int(if time_zone(&a[0])?.zone.changes_after(now()) { 3_600_000 } else { 0 }))
        })
        .method("boolean inDaylightTime(Date)", |_, a| {
            let at = Instant::from_millis(date(&a[1])?.0.get());
            Ok(Value::Bool(time_zone(&a[0])?.zone.is_daylight_at(at)))
        })
        .method("boolean useDaylightTime()", |_, a| {
            Ok(Value::Bool(time_zone(&a[0])?.zone.changes_after(now())))
        })
        .method("boolean observesDaylightTime()", |_, a| {
            Ok(Value::Bool(time_zone(&a[0])?.zone.changes_after(now())))
        })
        .method("ZoneId toZoneId()", |_, a| Ok(Value::obj(time_zone(&a[0])?.zone.clone())));
}

// SimpleDateFormat.

#[derive(Clone)]
enum Item {
    Text(String),
    /// A letter and how often it stands there.
    Part(char, usize),
}

const LETTERS: &str = "GyYMLwWDdFEuaHkKhmsSzZX";

fn read_pattern(pattern: &str) -> Result<Vec<Item>> {
    let mut items: Vec<Item> = Vec::new();
    let mut chars = pattern.chars().peekable();
    let text = |items: &mut Vec<Item>, c: char| match items.last_mut() {
        Some(Item::Text(text)) => text.push(c),
        _ => items.push(Item::Text(c.to_string())),
    };
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.next_if_eq(&'\'').is_some() {
                text(&mut items, '\'');
                continue;
            }
            loop {
                match chars.next() {
                    Some('\'') if chars.next_if_eq(&'\'').is_some() => text(&mut items, '\''),
                    Some('\'') => break,
                    Some(c) => text(&mut items, c),
                    None => return Err(illegal_argument("Unterminated quote")),
                }
            }
        } else if c.is_ascii_alphabetic() {
            if !LETTERS.contains(c) {
                return Err(illegal_argument(format!("Illegal pattern character '{c}'")));
            }
            let mut count = 1;
            while chars.next_if_eq(&c).is_some() {
                count += 1;
            }
            items.push(Item::Part(c, count));
        } else {
            text(&mut items, c);
        }
    }
    Ok(items)
}

fn write_date(items: &[Item], millis: i64, zone: &Zone) -> Result<String> {
    let instant = Instant::from_millis(millis);
    let at = Temporal::at_zone(instant, zone.clone())?;
    let mut out = String::new();
    for item in items {
        let (letter, count) = match item {
            Item::Text(text) => {
                out.push_str(text);
                continue;
            }
            Item::Part(letter, count) => (*letter, *count),
        };
        let mut number = |field: Field| -> Result<()> {
            meter::reserve(count)?;
            out.push_str(&format!("{:0>count$}", at.get(field)?));
            Ok(())
        };
        let style = if count > 3 { Style::Full } else { Style::Short };
        let name = |field: Field| -> Result<String> {
            Ok(names::name(field, at.get(field)?, style).unwrap_or_default())
        };
        let offset = zone.offset_at(instant);
        match letter {
            'y' | 'Y' if count == 2 => {
                let year = at.get(if letter == 'y' { Field::YearOfEra } else { Field::WeekBasedYear })?;
                out.push_str(&format!("{:02}", year % 100));
            }
            'y' => number(Field::YearOfEra)?,
            'Y' => number(Field::WeekBasedYear)?,
            'M' | 'L' if count > 2 => out.push_str(&name(Field::MonthOfYear)?),
            'M' | 'L' => number(Field::MonthOfYear)?,
            'w' => number(Field::WeekOfWeekBasedYear)?,
            'W' | 'F' => number(Field::AlignedWeekOfMonth)?,
            'D' => number(Field::DayOfYear)?,
            'd' => number(Field::DayOfMonth)?,
            'u' => number(Field::DayOfWeek)?,
            'H' => number(Field::HourOfDay)?,
            'k' => number(Field::ClockHourOfDay)?,
            'K' => number(Field::HourOfAmPm)?,
            'h' => number(Field::ClockHourOfAmPm)?,
            'm' => number(Field::MinuteOfHour)?,
            's' => number(Field::SecondOfMinute)?,
            'S' => number(Field::MilliOfSecond)?,
            'E' => out.push_str(&name(Field::DayOfWeek)?),
            'a' => out.push_str(&name(Field::AmPmOfDay)?),
            'G' => out.push_str(if at.get(Field::Year)? > 0 { "AD" } else { "BC" }),
            'z' if *zone == Zone::UTC => out.push_str("GMT"),
            'z' => {
                let long = names::zone(&zone.id(), Some(zone.is_daylight_at(instant))).filter(|_| count > 3);
                out.push_str(&long.map_or_else(|| zone.abbreviation_at(instant), str::to_string));
            }
            'X' if offset == 0 => out.push('Z'),
            _ => {
                let (sign, minutes) = (if offset < 0 { '-' } else { '+' }, offset.unsigned_abs() / 60);
                let colon = if letter == 'X' && count == 3 { ":" } else { "" };
                out.push_str(&format!("{sign}{:02}", minutes / 60));
                if letter == 'Z' || count > 1 {
                    out.push_str(&format!("{colon}{:02}", minutes % 60));
                }
            }
        }
    }
    Ok(out)
}

/// Reads a date as leniently as Java: a 32nd of January is a 1st of February,
/// and what follows the date does not matter.
fn read_date(items: &[Item], text: &str, zone: &Zone) -> Option<i64> {
    let (mut year, mut month, mut day, mut in_day) = (1970i64, 1i64, 1i64, 0i64);
    let (mut afternoon, mut offset) = (None, None);
    let mut rest = text;
    for (at, item) in items.iter().enumerate() {
        let (letter, count) = match item {
            Item::Text(text) => {
                rest = rest.strip_prefix(text.as_str())?;
                continue;
            }
            Item::Part(letter, count) => (*letter, *count),
        };
        let named = match letter {
            'E' => Some(Field::DayOfWeek),
            'a' => Some(Field::AmPmOfDay),
            'M' | 'L' if count > 2 => Some(Field::MonthOfYear),
            _ => None,
        };
        rest = rest.trim_start();
        if let Some(field) = named {
            let (value, len) = names::find(field, rest, Style::Full, true)
                .or_else(|| names::find(field, rest, Style::Short, true))?;
            rest = &rest[len..];
            match field {
                Field::MonthOfYear => month = value,
                Field::AmPmOfDay => afternoon = Some(value),
                _ => {}
            }
            continue;
        }
        if matches!(letter, 'z' | 'Z' | 'X') {
            let end =
                rest.find(|c: char| !(c.is_ascii_alphanumeric() || "+-:".contains(c))).unwrap_or(rest.len());
            let id = &rest[..end];
            offset = Some(match id {
                "GMT" | "UTC" | "Z" => 0,
                _ => read_offset(id.strip_prefix("GMT").unwrap_or(id)).ok()?,
            });
            rest = &rest[end..];
            continue;
        }
        // Numbers without anything between them share out the digits.
        let adjacent = matches!(items.get(at + 1), Some(Item::Part(next, n)) if !"EazZX".contains(*next) && (!"ML".contains(*next) || *n < 3));
        let sign = usize::from(rest.starts_with('-') && !adjacent);
        let digits = rest[sign..].bytes().take_while(u8::is_ascii_digit).count();
        let len = sign + if adjacent { digits.min(count) } else { digits };
        let value: i64 = rest.get(..len)?.parse().ok()?;
        rest = &rest[len..];
        match letter {
            'y' | 'Y' if count <= 2 && len == 2 => year = two_digits(value)?,
            'y' | 'Y' => year = value,
            'M' | 'L' => month = value,
            'd' => day = value,
            'D' => (month, day) = (1, value),
            'H' | 'K' => in_day = in_day.checked_add(value.checked_mul(3_600_000)?)?,
            'k' => {
                in_day = in_day.checked_add(if value == 24 { 0 } else { value.checked_mul(3_600_000)? })?
            }
            'h' => {
                in_day = in_day.checked_add(if value == 12 { 0 } else { value.checked_mul(3_600_000)? })?
            }
            'm' => in_day = in_day.checked_add(value.checked_mul(60_000)?)?,
            's' => in_day = in_day.checked_add(value.checked_mul(1_000)?)?,
            'S' => in_day = in_day.checked_add(value)?,
            _ => {}
        }
    }
    in_day = in_day.checked_add(if afternoon == Some(1) { 43_200_000 } else { 0 })?;
    let first = Day::new(year, 1, 1).ok()?.plus_months(month.checked_sub(1)?).ok()?;
    let date = first.plus_days(day.checked_sub(1)?).ok()?.plus_days(in_day.div_euclid(86_400_000)).ok()?;
    let local = DateTime { date, time: Time(in_day.rem_euclid(86_400_000) * 1_000_000) };
    let offset = match offset {
        Some(offset) => offset,
        None => zone.resolve(local, None).ok()?.1,
    };
    let seconds = local.seconds() - offset as i64;
    seconds.checked_mul(1000)?.checked_add(local.time.nano() / 1_000_000)
}

/// `24` is 2024: within eighty years before and twenty after now.
fn two_digits(value: i64) -> Option<i64> {
    let year = DateTime::from_seconds(now().seconds, 0).ok()?.date.year as i64;
    let guess = year / 100 * 100 + value;
    Some(if guess > year + 20 {
        guess - 100
    } else if guess <= year - 80 {
        guess + 100
    } else {
        guess
    })
}

struct DateFormat {
    pattern: RefCell<(String, Vec<Item>)>,
    zone: RefCell<TimeZone>,
    lenient: Cell<bool>,
}

impl Object for DateFormat {
    fn class(&self) -> ClassId {
        types::SIMPLE_DATE_FORMAT
    }
}

fn date_format(value: &Value) -> Result<&DateFormat> {
    value.as_obj::<DateFormat>().ok_or_else(|| wrong_class(value, ty::class(types::DATE_FORMAT)))
}

fn new_date_format(a: &[Value]) -> Result {
    let pattern =
        a.first().map_or(Ok("M/d/yy, h:mm a"), |p| p.as_str().map_err(|_| null_pointer("pattern")))?;
    Ok(Value::obj(DateFormat {
        pattern: RefCell::new((pattern.to_string(), read_pattern(pattern)?)),
        zone: RefCell::new(TimeZone::named("GMT")),
        lenient: Cell::new(true),
    }))
}

fn install_date_format(b: &mut Builder) {
    b.class(types::DATE_FORMAT)
        .method("String format(Object)", |_, a| {
            let millis = match (&a[1], instant_of(&a[1])) {
                (_, Some(at)) => at.millis()?,
                (number, _) if number.is_number() => number.to_i64(),
                _ => return Err(illegal_argument("Cannot format given Object as a Date")),
            };
            let own = date_format(&a[0])?;
            write_date(&own.pattern.borrow().1, millis, &own.zone.borrow().zone).map(Value::str)
        })
        .method("Date parse(String)", |_, a| {
            let (own, text) = (date_format(&a[0])?, a[1].as_str()?);
            meter::work(text.len());
            match read_date(&own.pattern.borrow().1, text, &own.zone.borrow().zone) {
                Some(millis) => new_date(millis),
                None => Err(throw(types::PARSE_EXCEPTION, format!("Unparseable date: \"{text}\""))),
            }
        })
        .method("TimeZone getTimeZone()", |_, a| Ok(Value::obj(date_format(&a[0])?.zone.borrow().clone())))
        .method("void setTimeZone(TimeZone)", |_, a| {
            *date_format(&a[0])?.zone.borrow_mut() = time_zone(&a[1])?.clone();
            Ok(Value::Null)
        })
        .method("boolean isLenient()", |_, a| Ok(Value::Bool(date_format(&a[0])?.lenient.get())))
        .method("void setLenient(boolean)", |_, a| {
            date_format(&a[0])?.lenient.set(a[1].truth());
            Ok(Value::Null)
        });
    b.class(types::SIMPLE_DATE_FORMAT)
        .create("()", |_, a| new_date_format(a))
        .create("(String)", |_, a| new_date_format(a))
        .create("(String, Locale)", |_, a| new_date_format(a))
        .method("void applyPattern(String)", |_, a| {
            let pattern = a[1].as_str()?;
            *date_format(&a[0])?.pattern.borrow_mut() = (pattern.to_string(), read_pattern(pattern)?);
            Ok(Value::Null)
        })
        .method("String toPattern()", |_, a| Ok(Value::str(date_format(&a[0])?.pattern.borrow().0.as_str())));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(pattern: &str, value: f64) -> String {
        Shape::read(pattern, (',', '.')).unwrap().format(&Value::Double(value)).unwrap()
    }

    #[test]
    fn numbers_in_shape() {
        for (pattern, value, wanted) in [
            ("#,##0.00", 1234567.891, "1,234,567.89"),
            ("#.##", -0.001, "-0"),
            ("00.0%", 0.256, "25.6%"),
            ("0.###E0", 12345.0, "1.234E4"),
            ("##0.##E0", 12345.0, "12.3E3"),
            ("'#'0;(0)", -7.0, "(7)"),
            ("#,####", 1234567.0, "123,4567"),
            ("#.00", 0.5, ".50"),
        ] {
            assert_eq!(show(pattern, value), wanted, "{pattern}");
        }
    }

    #[test]
    fn dates_that_overflow_move_on() {
        let items = read_pattern("yyyyMMdd").unwrap();
        assert_eq!(read_date(&items, "20240132", &Zone::UTC), Some(1_706_745_600_000));
        assert_eq!(read_date(&items, "2024x", &Zone::UTC), None);
        assert_eq!(two_digits(24), Some(2024));
    }
}
