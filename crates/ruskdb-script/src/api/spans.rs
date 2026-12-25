//! `Duration` and `Period`: lengths of time.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use super::Builder;
use super::string::chars;
use super::time::{day, instant, moved, own, unit};
use crate::error::{Result, arithmetic, date_time, null_pointer, throw};
use crate::ops::wrong_class;
use crate::text::Out;
use crate::time::calendar::{Date, overflow};
use crate::time::parse::amounts;
use crate::time::{Field, Temporal, Unit};
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Value, hash_long};

const SECOND: i128 = 1_000_000_000;

/// A `Duration` or a `Period` that does not belong to a thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Length {
    /// Seconds and nanoseconds.
    Time(i64, i64),
    /// Years, months and days.
    Days([i32; 3]),
}

pub(crate) fn length_of(value: &Value) -> Option<Length> {
    if let Some(time) = value.as_obj::<Duration>() {
        return Some(Length::Time(time.seconds(), time.nano()));
    }
    value.as_obj().map(|Period(days)| Length::Days(*days))
}

impl Length {
    pub(crate) fn value(&self) -> Value {
        match self {
            Length::Time(seconds, nanos) => {
                Value::obj(Duration(i128::from(*seconds) * SECOND + i128::from(*nanos)))
            }
            Length::Days(days) => Value::obj(Period(*days)),
        }
    }
}

/// In nanoseconds, with seconds that fit a `long`.
#[derive(Clone, Copy, PartialEq)]
struct Duration(i128);

impl Duration {
    fn new(nanos: i128) -> Result<Duration> {
        i64::try_from(nanos.div_euclid(SECOND)).map(|_| Duration(nanos)).map_err(|_| overflow())
    }

    fn seconds(self) -> i64 {
        self.0.div_euclid(SECOND) as i64
    }

    fn nano(self) -> i64 {
        self.0.rem_euclid(SECOND) as i64
    }

    fn whole(self, unit: i128) -> Result {
        i64::try_from(self.0 / unit).map(Value::Long).map_err(|_| overflow())
    }
}

impl Object for Duration {
    fn class(&self) -> ClassId {
        types::DURATION
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        if self.0 == 0 {
            return out.push("PT0S");
        }
        // The whole seconds may have another sign than the fraction.
        let total = self.0 / SECOND;
        let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
        let mut text = "PT".to_string();
        if hours != 0 {
            text.push_str(&format!("{hours}H"));
        }
        if minutes != 0 {
            text.push_str(&format!("{minutes}M"));
        }
        let fraction = (self.0 % SECOND).unsigned_abs();
        if seconds != 0 || fraction != 0 {
            let sign = if seconds == 0 && self.0 < 0 { "-" } else { "" };
            text.push_str(&format!("{sign}{seconds}"));
            if fraction != 0 {
                text.push_str(&format!(".{}", format!("{fraction:09}").trim_end_matches('0')));
            }
            text.push('S');
        }
        out.push(&text)
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Duration>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        hash_long(self.seconds()).wrapping_add(51i32.wrapping_mul(self.nano() as i32))
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        Some(self.0.cmp(&other.as_obj::<Duration>()?.0))
    }
}

/// Years, months and days.
#[derive(Clone, Copy, PartialEq)]
struct Period([i32; 3]);

impl Object for Period {
    fn class(&self) -> ClassId {
        types::PERIOD
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        if self.0 == [0; 3] {
            return out.push("P0D");
        }
        out.push("P")?;
        for (number, letter) in self.0.into_iter().zip("YMD".chars()) {
            if number != 0 {
                out.push(&format!("{number}{letter}"))?;
            }
        }
        Ok(())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Period>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        let [years, months, days] = self.0;
        years.wrapping_add(months.rotate_left(8)).wrapping_add(days.rotate_left(16))
    }
}

impl Period {
    fn made(parts: [i64; 3]) -> Result {
        let fitting = parts.map(|part| i32::try_from(part).ok());
        match fitting {
            [Some(years), Some(months), Some(days)] => Ok(Value::obj(Period([years, months, days]))),
            _ => Err(arithmetic("integer overflow")),
        }
    }

    fn months(self) -> i64 {
        self.0[0] as i64 * 12 + self.0[1] as i64
    }

    fn wide(self) -> [i64; 3] {
        self.0.map(i64::from)
    }
}

/// Adds or subtracts an amount of time.
pub(super) fn add(amount: &Value, at: &Temporal, sign: i64) -> Result<Temporal> {
    if let Some(duration) = amount.as_obj::<Duration>() {
        let mut at = at.clone();
        if duration.seconds() != 0 {
            at = moved(&at, duration.seconds(), Unit::Seconds, sign)?;
        }
        if duration.nano() != 0 {
            at = moved(&at, duration.nano(), Unit::Nanos, sign)?;
        }
        return Ok(at);
    }
    let Some(period) = amount.as_obj::<Period>().copied() else {
        return Err(null_pointer("amount"));
    };
    let [years, months, days] = period.wide();
    let mut at = at.clone();
    if months == 0 && years != 0 {
        at = moved(&at, years, Unit::Years, sign)?;
    } else if period.months() != 0 {
        at = moved(&at, period.months(), Unit::Months, sign)?;
    }
    if days != 0 {
        at = moved(&at, days, Unit::Days, sign)?;
    }
    Ok(at)
}

/// Years, months and days from one date to another.
pub(super) fn between(start: Date, end: Date) -> Result {
    let mut months = end.proleptic_month() - start.proleptic_month();
    let mut days = end.day as i64 - start.day as i64;
    if months > 0 && days < 0 {
        months -= 1;
        days = end.epoch_day() - start.plus_months(months)?.epoch_day();
    } else if months < 0 && days > 0 {
        months += 1;
        days -= end.length_of_month();
    }
    Period::made([months / 12, months % 12, days])
}

pub(super) fn seconds(seconds: i32) -> Value {
    Value::obj(Duration(seconds as i128 * SECOND))
}

/// How long a unit lasts.
pub(super) fn length(unit: Unit) -> Value {
    Value::obj(Duration(match unit {
        Unit::Forever => i64::MAX as i128 * SECOND + SECOND - 1,
        unit => unit.nanos().map_or(unit.estimate() as i128 * SECOND, i128::from),
    }))
}

fn duration(value: &Value) -> Result<Duration> {
    match value.as_obj::<Duration>() {
        Some(duration) => Ok(*duration),
        None if value.is_null() => Err(null_pointer("duration")),
        None => Err(wrong_class(value, ty::class(types::DURATION))),
    }
}

fn period(value: &Value) -> Result<Period> {
    match value.as_obj::<Period>() {
        Some(period) => Ok(*period),
        None if value.is_null() => Err(null_pointer("period")),
        None => Err(wrong_class(value, ty::class(types::PERIOD))),
    }
}

fn duration_of(nanos: i128) -> Result {
    Duration::new(nanos).map(Value::obj)
}

/// So many of a unit, which has to be of the same length always.
fn units(amount: i64, unit: Unit) -> Result<i128> {
    let nanos = match unit {
        Unit::Days => 86_400 * SECOND,
        unit => unit
            .nanos()
            .map(i128::from)
            .ok_or_else(|| throw(types::UNSUPPORTED_TEMPORAL, "Unit must not have an estimated duration"))?,
    };
    Ok(amount as i128 * nanos)
}

pub(super) fn install(b: &mut Builder) {
    install_amounts(b);
    install_durations(b);
    install_periods(b);
}

fn install_amounts(b: &mut Builder) {
    b.class(types::TEMPORAL_AMOUNT)
        .method("Temporal addTo(Temporal)", |_, a| add(&a[0], own(&a[1])?, 1).map(Value::obj))
        .method("Temporal subtractFrom(Temporal)", |_, a| add(&a[0], own(&a[1])?, -1).map(Value::obj))
        .method("long get(TemporalUnit)", |_, a| {
            let unit = unit(&a[1])?;
            let found = match a[0].as_obj::<Period>() {
                Some(Period([years, months, days])) => match unit {
                    Unit::Years => Some(*years as i64),
                    Unit::Months => Some(*months as i64),
                    Unit::Days => Some(*days as i64),
                    _ => None,
                },
                None => match unit {
                    Unit::Seconds => Some(duration(&a[0])?.seconds()),
                    Unit::Nanos => Some(duration(&a[0])?.nano()),
                    _ => None,
                },
            };
            found.map(Value::Long).ok_or_else(|| unit.unsupported())
        })
        .method("List getUnits()", |_, a| {
            let units: &[Unit] = match a[0].as_obj::<Period>() {
                Some(_) => &[Unit::Years, Unit::Months, Unit::Days],
                None => &[Unit::Seconds, Unit::Nanos],
            };
            Ok(Value::list(units.iter().map(|unit| Value::obj(*unit)).collect()))
        });
}

fn install_durations(b: &mut Builder) {
    macro_rules! counted {
        ($members:expr, $($unit:ident)*) => {
            $members$(
                .fixed(concat!("Duration of", stringify!($unit), "(long)"), |_, a| {
                    duration_of(units(a[0].to_i64(), Unit::$unit)?)
                })
                .method(concat!("Duration plus", stringify!($unit), "(long)"), |_, a| {
                    duration_of(duration(&a[0])?.0 + units(a[1].to_i64(), Unit::$unit)?)
                })
                .method(concat!("Duration minus", stringify!($unit), "(long)"), |_, a| {
                    duration_of(duration(&a[0])?.0 - units(a[1].to_i64(), Unit::$unit)?)
                })
            )*
        };
    }
    counted!(b.class(types::DURATION), Days Hours Minutes Seconds Millis Nanos)
        .constant("Duration ZERO", || Value::obj(Duration(0)))
        .fixed("Duration between(Temporal, Temporal)", |_, a| {
            let (start, end) = (own(&a[0])?, own(&a[1])?);
            // Classes without seconds say so.
            start.until(end, Unit::Seconds)?;
            let nanos = match (start.to_class(types::INSTANT), end.to_class(types::INSTANT)) {
                (Ok(_), Ok(_)) => instant(&a[1])?.nanos() - instant(&a[0])?.nanos(),
                _ => {
                    let end = end.to_class(start.class())?;
                    let nanos = |at: &Temporal| -> Result<i128> {
                        let days = at.find(Field::EpochDay)?.unwrap_or(0) as i128;
                        Ok(days * 86_400 * SECOND + at.get(Field::NanoOfDay)? as i128)
                    };
                    nanos(&end)? - nanos(start)?
                }
            };
            duration_of(nanos)
        })
        .fixed("Duration from(TemporalAmount)", |_, a| match a[0].as_obj::<Duration>() {
            Some(_) => Ok(a[0].clone()),
            None => Err(throw(types::UNSUPPORTED_TEMPORAL, "Unit must not have an estimated duration")),
        })
        .fixed("Duration of(long, TemporalUnit)", |_, a| duration_of(units(a[0].to_i64(), unit(&a[1])?)?))
        .fixed("Duration ofSeconds(long, long)", |_, a| {
            duration_of(a[0].to_i64() as i128 * SECOND + a[1].to_i64() as i128)
        })
        .fixed("Duration parse(CharSequence)", |_, a| duration_of(amounts::duration(chars(&a[0])?.as_str())?))
        .method("Duration abs()", |_, a| duration_of(duration(&a[0])?.0.abs()))
        .method("int compareTo(Duration)", |_, a| {
            Ok(Value::Int(match duration(&a[0])?.0.cmp(&duration(&a[1])?.0) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            }))
        })
        .method("Duration dividedBy(long)", |_, a| match a[1].to_i64() {
            0 => Err(arithmetic("Cannot divide by zero")),
            by => duration_of(duration(&a[0])?.0 / by as i128),
        })
        .method("int getNano()", |_, a| Ok(Value::Int(duration(&a[0])?.nano() as i32)))
        .method("long getSeconds()", |_, a| Ok(Value::Long(duration(&a[0])?.seconds())))
        .method("boolean isNegative()", |_, a| Ok(Value::Bool(duration(&a[0])?.0 < 0)))
        .method("boolean isZero()", |_, a| Ok(Value::Bool(duration(&a[0])?.0 == 0)))
        .method("Duration plus(Duration)", |_, a| duration_of(duration(&a[0])?.0 + duration(&a[1])?.0))
        .method("Duration minus(Duration)", |_, a| duration_of(duration(&a[0])?.0 - duration(&a[1])?.0))
        .method("Duration plus(long, TemporalUnit)", |_, a| {
            duration_of(duration(&a[0])?.0 + units(a[1].to_i64(), unit(&a[2])?)?)
        })
        .method("Duration minus(long, TemporalUnit)", |_, a| {
            duration_of(duration(&a[0])?.0 - units(a[1].to_i64(), unit(&a[2])?)?)
        })
        .method("Duration multipliedBy(long)", |_, a| {
            let product = duration(&a[0])?.0.checked_mul(a[1].to_i64() as i128);
            duration_of(product.ok_or_else(overflow)?)
        })
        .method("Duration negated()", |_, a| duration_of(-duration(&a[0])?.0))
        .method("long toDays()", |_, a| duration(&a[0])?.whole(86_400 * SECOND))
        .method("long toHours()", |_, a| duration(&a[0])?.whole(3_600 * SECOND))
        .method("long toMinutes()", |_, a| duration(&a[0])?.whole(60 * SECOND))
        .method("long toMillis()", |_, a| {
            // Rounded down, unlike the others.
            let millis = duration(&a[0])?.0.div_euclid(SECOND / 1000);
            i64::try_from(millis).map(Value::Long).map_err(|_| overflow())
        })
        .method("long toNanos()", |_, a| duration(&a[0])?.whole(1))
        .method("Duration withNanos(int)", |_, a| {
            let nanos = Field::NanoOfSecond.check(a[1].to_i64())?;
            duration_of(duration(&a[0])?.seconds() as i128 * SECOND + nanos as i128)
        })
        .method("Duration withSeconds(long)", |_, a| {
            duration_of(a[1].to_i64() as i128 * SECOND + duration(&a[0])?.nano() as i128)
        });
}

/// Another period put together with this one.
fn plus_period(a: &[Value], sign: i64) -> Result {
    let own = period(&a[0])?.wide();
    let Some(more) = a[1].as_obj::<Period>() else {
        duration(&a[1])?;
        return Err(date_time("Unit must be Years, Months or Days, but was Seconds"));
    };
    let more = more.wide();
    Period::made([0, 1, 2].map(|at| own[at] + sign * more[at]))
}

/// One part of a period changed.
fn changed(a: &[Value], part: usize, change: impl Fn(i64, i64) -> i64) -> Result {
    let mut parts = period(&a[0])?.wide();
    parts[part] = change(parts[part], a[1].to_i64());
    Period::made(parts)
}

fn install_periods(b: &mut Builder) {
    macro_rules! parts {
        ($members:expr, $($name:literal $at:literal)*) => {
            $members$(
                .method(concat!("Period plus", $name, "(long)"), |_, a| changed(a, $at, i64::saturating_add))
                .method(concat!("Period minus", $name, "(long)"), |_, a| changed(a, $at, i64::saturating_sub))
                .method(concat!("Period with", $name, "(int)"), |_, a| changed(a, $at, |_, new| new))
                .method(concat!("int get", $name, "()"), |_, a| Ok(Value::Int(period(&a[0])?.0[$at])))
            )*
        };
    }
    parts!(b.class(types::PERIOD), "Years" 0 "Months" 1 "Days" 2)
        .constant("Period ZERO", || Value::obj(Period([0; 3])))
        .fixed("Period between(LocalDate, LocalDate)", |_, a| between(day(&a[0])?, day(&a[1])?))
        .fixed("Period from(TemporalAmount)", |_, a| match a[0].as_obj::<Period>() {
            Some(_) => Ok(a[0].clone()),
            None => {
                duration(&a[0])?;
                Err(date_time("Unit must be Years, Months or Days, but was Seconds"))
            }
        })
        .fixed("Period of(int, int, int)", |_, a| Period::made([a[0].to_i64(), a[1].to_i64(), a[2].to_i64()]))
        .fixed("Period ofDays(int)", |_, a| Period::made([0, 0, a[0].to_i64()]))
        .fixed("Period ofWeeks(int)", |_, a| Period::made([0, 0, a[0].to_i64() * 7]))
        .fixed("Period ofMonths(int)", |_, a| Period::made([0, a[0].to_i64(), 0]))
        .fixed("Period ofYears(int)", |_, a| Period::made([a[0].to_i64(), 0, 0]))
        .fixed("Period parse(CharSequence)", |_, a| {
            Ok(Value::obj(Period(amounts::period(chars(&a[0])?.as_str())?)))
        })
        .method("Period plus(TemporalAmount)", |_, a| plus_period(a, 1))
        .method("Period minus(TemporalAmount)", |_, a| plus_period(a, -1))
        .method("Period multipliedBy(int)", |_, a| {
            Period::made(period(&a[0])?.wide().map(|part| part * a[1].to_i64()))
        })
        .method("Period negated()", |_, a| Period::made(period(&a[0])?.wide().map(|part| -part)))
        .method("Period normalized()", |_, a| {
            let own = period(&a[0])?;
            Period::made([own.months() / 12, own.months() % 12, own.0[2] as i64])
        })
        .method("boolean isNegative()", |_, a| Ok(Value::Bool(period(&a[0])?.0.iter().any(|part| *part < 0))))
        .method("boolean isZero()", |_, a| Ok(Value::Bool(period(&a[0])?.0 == [0; 3])))
        .method("long toTotalMonths()", |_, a| Ok(Value::Long(period(&a[0])?.months())));
}
