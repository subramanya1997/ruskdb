//! `java.time`: points in time and their parts.

use super::Builder;
use super::misc::{compare_to, enum_value, millis_now};
use super::string::chars;
use super::zones::{WeekField, zone_of, zone_offset};
use super::{spans, zones};
use crate::error::{Result, date_time, null_pointer, throw, unsupported};
use crate::ops::wrong_class;
use crate::text::Out;
use crate::time::calendar::{
    DAY_NANOS, Date, DateTime, Instant, MAX_YEAR, MONTHS, Time, WEEKDAYS, highest, month_length,
};
use crate::time::format::{Formatter, formatter};
use crate::time::names::{self, Style};
use crate::time::parse::year_month;
use crate::time::zone::Zone;
use crate::time::{Field, Temporal, Unit};
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Value};
use crate::vm::Vm;

pub(super) fn install(b: &mut Builder) {
    install_accessors(b);
    install_dates(b);
    install_times(b);
    install_date_times(b);
    install_zoned(b);
    install_offset(b);
    install_instant(b);
    install_months_and_years(b);
    install_weekdays_and_months(b);
    install_fields(b);
    install_units(b);
    spans::install(b);
    zones::install(b);
}

/// The point in time a method is called on or gets as an argument.
pub(super) fn own(value: &Value) -> Result<&Temporal> {
    match value.as_obj::<Temporal>() {
        Some(at) => Ok(at),
        None if value.is_null() => Err(null_pointer("temporal")),
        None => Err(wrong_class(value, ty::class(types::TEMPORAL_ACCESSOR))),
    }
}

pub(super) fn unit(value: &Value) -> Result<Unit> {
    value.as_obj::<Unit>().copied().ok_or_else(|| null_pointer("unit"))
}

pub(super) fn day(value: &Value) -> Result<Date> {
    own(value)?.date().ok_or_else(|| null_pointer("date"))
}

fn time_of_day(value: &Value) -> Result<Time> {
    own(value)?.time().ok_or_else(|| null_pointer("time"))
}

fn local(value: &Value) -> Result<DateTime> {
    match own(value)? {
        Temporal::DateTime(at) | Temporal::Zoned(at, ..) | Temporal::Offset(at, _) => Ok(*at),
        _ => Err(null_pointer("localDateTime")),
    }
}

pub(super) fn instant(value: &Value) -> Result<Instant> {
    own(value)?.instant()?.ok_or_else(|| Field::InstantSeconds.unsupported())
}

fn done(at: Temporal) -> Result {
    Ok(Value::obj(at))
}

fn part(a: &[Value], field: Field) -> Result {
    Ok(Value::Int(own(&a[0])?.get(field)? as i32))
}

fn set(a: &[Value], field: Field) -> Result {
    own(&a[0])?.with(field, a[1].to_i64()).and_then(done)
}

/// Moves a point in time by so many units, forth or back.
fn shift(a: &[Value], unit: Unit, sign: i64) -> Result {
    moved(own(&a[0])?, a[1].to_i64(), unit, sign).and_then(done)
}

pub(super) fn moved(at: &Temporal, amount: i64, unit: Unit, sign: i64) -> Result<Temporal> {
    match amount.checked_mul(sign) {
        Some(amount) => at.plus(amount, unit),
        // The smallest number has no opposite.
        None => at.plus(i64::MAX, unit)?.plus(1, unit),
    }
}

fn plus_unit(_: &mut Vm, a: &[Value]) -> Result {
    shift(a, unit(&a[2])?, 1)
}

fn minus_unit(_: &mut Vm, a: &[Value]) -> Result {
    shift(a, unit(&a[2])?, -1)
}

fn plus_amount(_: &mut Vm, a: &[Value]) -> Result {
    spans::add(&a[1], own(&a[0])?, 1).and_then(done)
}

fn minus_amount(_: &mut Vm, a: &[Value]) -> Result {
    spans::add(&a[1], own(&a[0])?, -1).and_then(done)
}

fn with_field(_: &mut Vm, a: &[Value]) -> Result {
    let (at, value) = (own(&a[0])?, a[2].to_i64());
    match a[1].as_obj::<WeekField>() {
        Some(field) => field.set(at, value),
        None => at.with(field(&a[1])?, value),
    }
    .and_then(done)
}

/// `with(adjuster)`: a function, or a point in time whose fields are taken.
fn with_adjuster(vm: &mut Vm, a: &[Value]) -> Result {
    let at = own(&a[0])?;
    let Some(model) = a[1].as_obj::<Temporal>() else {
        let result = vm.call(&a[1], &a[..1])?;
        return if result.class() == a[0].class() || result.is_null() {
            Ok(result)
        } else {
            Err(wrong_class(&result, ty::class(at.class())))
        };
    };
    adjust(at, model).and_then(done)
}

fn adjust(at: &Temporal, model: &Temporal) -> Result<Temporal> {
    let mut at = at.clone();
    let fields: &[Field] = match model {
        Temporal::Date(_) => &[Field::EpochDay],
        Temporal::Time(_) => &[Field::NanoOfDay],
        Temporal::DateTime(_) => &[Field::EpochDay, Field::NanoOfDay],
        Temporal::Zoned(..) | Temporal::Offset(..) => {
            &[Field::EpochDay, Field::NanoOfDay, Field::OffsetSeconds]
        }
        Temporal::Instant(_) => &[Field::InstantSeconds, Field::NanoOfSecond],
        Temporal::Year(_) => &[Field::Year],
        Temporal::YearMonth(..) => &[Field::ProlepticMonth],
        Temporal::Weekday(_) => &[Field::DayOfWeek],
        Temporal::Month(_) => &[Field::MonthOfYear],
        Temporal::Parsed(_) => &[],
    };
    for field in fields {
        at = at.with(*field, model.get(*field)?)?;
    }
    Ok(at)
}

fn until(_: &mut Vm, a: &[Value]) -> Result {
    own(&a[0])?.until(own(&a[1])?, unit(&a[2])?).map(Value::Long)
}

fn truncated(_: &mut Vm, a: &[Value]) -> Result {
    own(&a[0])?.truncated(unit(&a[1])?).and_then(done)
}

fn before(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Bool(own(&a[0])?.order(own(&a[1])?).is_some_and(|order| order.is_lt())))
}

fn after(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Bool(own(&a[0])?.order(own(&a[1])?).is_some_and(|order| order.is_gt())))
}

fn equal(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Bool(own(&a[0])?.order(own(&a[1])?).is_some_and(|order| order.is_eq())))
}

/// Years, months and days are compared by how far they are apart.
fn distance(a: &Temporal, b: &Temporal) -> Option<i32> {
    let dates = |a: Date, b: Date| {
        let months = a.month as i32 - b.month as i32;
        let parts = [a.year.wrapping_sub(b.year), months, a.day as i32 - b.day as i32];
        parts.into_iter().find(|part| *part != 0).unwrap_or(0)
    };
    match (a, b) {
        (Temporal::Date(a), Temporal::Date(b)) => Some(dates(*a, *b)),
        (Temporal::DateTime(a), Temporal::DateTime(b)) if a.date != b.date => Some(dates(a.date, b.date)),
        (Temporal::Year(a), Temporal::Year(b)) => Some(a.wrapping_sub(*b)),
        (Temporal::YearMonth(y, m), Temporal::YearMonth(y2, m2)) => {
            Some(if y == y2 { *m as i32 - *m2 as i32 } else { y.wrapping_sub(*y2) })
        }
        _ => None,
    }
}

fn compared(vm: &mut Vm, a: &[Value]) -> Result {
    match distance(own(&a[0])?, own(&a[1])?) {
        Some(distance) => Ok(Value::Int(distance)),
        None => compare_to(vm, a),
    }
}

fn formatted(_: &mut Vm, a: &[Value]) -> Result {
    formatter(&a[1])?.format(own(&a[0])?).map(Value::str)
}

fn from(a: &[Value], class: ClassId) -> Result {
    own(&a[0])?.to_class(class).and_then(done)
}

fn parsed(a: &[Value], class: ClassId, constant: &str) -> Result {
    let text = if a[0].is_null() { Err(null_pointer("text")) } else { chars(&a[0]) }?;
    let default;
    let formatter = match a.get(1) {
        Some(given) => formatter(given)?,
        None => {
            default = Formatter::constant(constant).ok_or_else(|| null_pointer("formatter"))?;
            &default
        }
    };
    formatter.parse_as(text.as_str(), class).and_then(done)
}

fn leap(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Bool(own(&a[0])?.is_leap()))
}

fn length_of_year(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Int(365 + i32::from(own(&a[0])?.is_leap())))
}

fn month_of(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::Month(own(&a[0])?.get(Field::MonthOfYear)? as u8))
}

fn weekday_of(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::Weekday(own(&a[0])?.get(Field::DayOfWeek)? as u8))
}

/// Milliseconds since 1970.
fn millis(_: &mut Vm, a: &[Value]) -> Result {
    instant(&a[0])?.millis().map(Value::Long)
}

fn epoch_second(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Long(instant(&a[0])?.seconds))
}

fn to_instant(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::Instant(instant(&a[0])?))
}

fn to_date(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::Date(local(&a[0])?.date))
}

fn to_time(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::Time(local(&a[0])?.time))
}

fn to_local(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::DateTime(local(&a[0])?))
}

// Declarations that several classes share.

/// Adding, subtracting and setting, with results of the class itself.
macro_rules! moving {
    ($b:ident $class:ident $name:literal $($unit:ident)*) => {
        $b.class(types::$class)
            .method(concat!($name, " plus(TemporalAmount)"), plus_amount)
            .method(concat!($name, " minus(TemporalAmount)"), minus_amount)
            .method(concat!($name, " plus(long, TemporalUnit)"), plus_unit)
            .method(concat!($name, " minus(long, TemporalUnit)"), minus_unit)
            .method(concat!($name, " with(TemporalAdjuster)"), with_adjuster)
            .method(concat!($name, " with(TemporalField, long)"), with_field)
            $(
                .method(concat!($name, " plus", stringify!($unit), "(long)"), |_, a| shift(a, Unit::$unit, 1))
                .method(concat!($name, " minus", stringify!($unit), "(long)"), |_, a| shift(a, Unit::$unit, -1))
            )*
    };
}

/// Getters of single fields.
macro_rules! getters {
    ($members:expr, $($getter:literal $field:ident)*) => {
        $members$(.method(concat!("int ", $getter, "()"), |_, a| part(a, Field::$field)))*
    };
}

/// `withYear(int)` and the like.
macro_rules! setters {
    ($members:expr, $name:literal $($setter:literal $field:ident)*) => {
        $members$(.method(concat!($name, " ", $setter, "(int)"), |_, a| set(a, Field::$field)))*
    };
}

/// The static methods that read a class from something else.
macro_rules! reading {
    ($members:expr, $class:ident $name:literal $constant:literal) => {
        $members
            .fixed(concat!($name, " from(TemporalAccessor)"), |_, a| from(a, types::$class))
            .fixed(concat!($name, " parse(CharSequence)"), |_, a| parsed(a, types::$class, $constant))
            .fixed(concat!($name, " parse(CharSequence, DateTimeFormatter)"), |_, a| {
                parsed(a, types::$class, $constant)
            })
    };
}

macro_rules! comparing {
    ($members:expr, $name:literal) => {
        $members
            .method(concat!("int compareTo(", $name, ")"), compared)
            .method(concat!("boolean isAfter(", $name, ")"), after)
            .method(concat!("boolean isBefore(", $name, ")"), before)
    };
}

fn install_accessors(b: &mut Builder) {
    b.class(types::TEMPORAL_ACCESSOR)
        .method("int get(TemporalField)", |_, a| get(a, true).map(|v| Value::Int(v as i32)))
        .method("long getLong(TemporalField)", |_, a| get(a, false).map(Value::Long))
        .method("long getMillis()", millis)
        .method("long toEpochMilli()", millis)
        .method("boolean isSupported(TemporalField)", |_, a| {
            if a[1].is_null() || a[0].as_obj::<Zone>().is_some() {
                return Ok(Value::Bool(matches!(a[1].as_obj(), Some(Field::OffsetSeconds))));
            }
            let at = own(&a[0])?;
            Ok(Value::Bool(match a[1].as_obj::<WeekField>() {
                Some(_) => at.date().is_some(),
                None => at.find(field(&a[1])?)?.is_some(),
            }))
        })
        .method("ValueRange range(TemporalField)", |_, a| {
            let (at, field) = (own(&a[0])?, field(&a[1])?);
            at.get(field)?;
            Ok(Value::obj(Range::at(at, field)))
        });
    b.class(types::TEMPORAL)
        .method("Temporal plus(TemporalAmount)", plus_amount)
        .method("Temporal minus(TemporalAmount)", minus_amount)
        .method("Temporal plus(long, TemporalUnit)", plus_unit)
        .method("Temporal minus(long, TemporalUnit)", minus_unit)
        .method("Temporal with(TemporalAdjuster)", with_adjuster)
        .method("Temporal with(TemporalField, long)", with_field)
        .method("long until(Temporal, TemporalUnit)", until);
    b.class(types::TEMPORAL_ADJUSTER).interface("Temporal adjustInto(Temporal)").method(
        "Temporal adjustInto(Temporal)",
        |vm, a| match a[0].as_obj::<Temporal>() {
            Some(model) => adjust(own(&a[1])?, model).and_then(done),
            None => vm.call(&a[0], &a[1..]),
        },
    );
    install_adjusters(b);
}

fn get(a: &[Value], small: bool) -> Result<i64> {
    if let Some(zone) = a[0].as_obj::<Zone>() {
        return match (zone, field(&a[1])?) {
            (Zone::Offset(offset), Field::OffsetSeconds) => Ok(*offset as i64),
            (_, field) => Err(field.unsupported()),
        };
    }
    let at = own(&a[0])?;
    if let Some(field) = a[1].as_obj::<WeekField>() {
        return field.get(at);
    }
    let field = field(&a[1])?;
    let value = at.get(field)?;
    let (low, high) = field.range();
    if small && (i32::try_from(low).is_err() || i32::try_from(high).is_err()) {
        let name = field.name();
        return Err(throw(
            types::UNSUPPORTED_TEMPORAL,
            format!("Invalid field '{name}' for get() method, use getLong() instead"),
        ));
    }
    Ok(value)
}

pub(super) fn field(value: &Value) -> Result<Field> {
    match value.as_obj::<Field>() {
        Some(field) => Ok(*field),
        None if value.is_null() => Err(null_pointer("field")),
        None => Err(wrong_class(value, ty::class(types::CHRONO_FIELD))),
    }
}

/// `TemporalAdjusters`: functions from a date to another one.
fn install_adjusters(b: &mut Builder) {
    macro_rules! adjusters {
        ($members:expr, $($signature:literal $code:expr;)*) => {
            $members$(.fixed(concat!("TemporalAdjuster ", $signature), |_, a| {
                Ok(crate::function::Lambda::made($code, a.to_vec(), types::TEMPORAL_ADJUSTER))
            }))*
        };
    }
    /// The next day of a kind, from a number of days on.
    fn to_weekday(at: &Temporal, wanted: &Value, least: i64, sign: i64) -> Result {
        let wanted = own(wanted)?.get(Field::DayOfWeek)?;
        let away = (sign * (wanted - at.get(Field::DayOfWeek)?) - least).rem_euclid(7) + least;
        moved(at, away, Unit::Days, sign).and_then(done)
    }
    fn in_month(at: &Temporal, ordinal: i64, weekday: &Value) -> Result {
        let weekday = own(weekday)?.get(Field::DayOfWeek)?;
        if ordinal >= 0 {
            let first = at.with(Field::DayOfMonth, 1)?;
            let days = (weekday - first.get(Field::DayOfWeek)?).rem_euclid(7) + (ordinal - 1) * 7;
            return first.plus(days, Unit::Days).and_then(done);
        }
        let last = last_of_month(at)?;
        let days = (last.get(Field::DayOfWeek)? - weekday).rem_euclid(7) + (-ordinal - 1) * 7;
        last.plus(-days, Unit::Days).and_then(done)
    }
    fn last_of_month(at: &Temporal) -> Result<Temporal> {
        at.with(Field::DayOfMonth, 1)?.plus(1, Unit::Months)?.plus(-1, Unit::Days)
    }
    adjusters! {
        b.class(types::TEMPORAL_ADJUSTERS),
        "dayOfWeekInMonth(int, DayOfWeek)" |_, h, a| in_month(own(&a[0])?, h[0].0.to_i64(), &h[1].0);
        "firstDayOfMonth()" |_, _, a| own(&a[0])?.with(Field::DayOfMonth, 1).and_then(done);
        "firstDayOfNextMonth()" |_, _, a| own(&a[0])?.with(Field::DayOfMonth, 1)?.plus(1, Unit::Months).and_then(done);
        "firstDayOfNextYear()" |_, _, a| own(&a[0])?.with(Field::DayOfYear, 1)?.plus(1, Unit::Years).and_then(done);
        "firstDayOfYear()" |_, _, a| own(&a[0])?.with(Field::DayOfYear, 1).and_then(done);
        "firstInMonth(DayOfWeek)" |_, h, a| in_month(own(&a[0])?, 1, &h[0].0);
        "lastDayOfMonth()" |_, _, a| last_of_month(own(&a[0])?).and_then(done);
        "lastDayOfYear()" |_, _, a| {
            own(&a[0])?.with(Field::DayOfYear, 1)?.plus(1, Unit::Years)?.plus(-1, Unit::Days).and_then(done)
        };
        "lastInMonth(DayOfWeek)" |_, h, a| in_month(own(&a[0])?, -1, &h[0].0);
        "next(DayOfWeek)" |_, h, a| to_weekday(own(&a[0])?, &h[0].0, 1, 1);
        "nextOrSame(DayOfWeek)" |_, h, a| to_weekday(own(&a[0])?, &h[0].0, 0, 1);
        "ofDateAdjuster(UnaryOperator)" |vm, h, a| {
            let date = done(own(&a[0])?.to_class(types::LOCAL_DATE)?)?;
            let changed = vm.call(&h[0].0, &[date])?;
            adjust(own(&a[0])?, own(&changed)?).and_then(done)
        };
        "previous(DayOfWeek)" |_, h, a| to_weekday(own(&a[0])?, &h[0].0, 1, -1);
        "previousOrSame(DayOfWeek)" |_, h, a| to_weekday(own(&a[0])?, &h[0].0, 0, -1);
    };
}

fn install_dates(b: &mut Builder) {
    b.class(types::CHRONO_LOCAL_DATE)
        .method("String format(DateTimeFormatter)", formatted)
        .method("int compareTo(ChronoLocalDate)", compared)
        .method("boolean isAfter(ChronoLocalDate)", after)
        .method("boolean isBefore(ChronoLocalDate)", before)
        .method("boolean isEqual(ChronoLocalDate)", equal)
        .method("boolean isLeapYear()", leap)
        .method("int lengthOfMonth()", |_, a| Ok(Value::Int(day(&a[0])?.length_of_month() as i32)))
        .method("int lengthOfYear()", length_of_year)
        .method("long toEpochDay()", |_, a| Ok(Value::Long(day(&a[0])?.epoch_day())));
    let members = moving!(b LOCAL_DATE "LocalDate" Days Weeks Months Years);
    let members = reading!(members, LOCAL_DATE "LocalDate" "ISO_LOCAL_DATE");
    let members = getters!(members, "getDayOfMonth" DayOfMonth "getDayOfYear" DayOfYear "getMonthValue" MonthOfYear "getYear" Year);
    let members = setters!(members, "LocalDate" "withDayOfMonth" DayOfMonth "withDayOfYear" DayOfYear "withMonth" MonthOfYear "withYear" Year);
    members
        .fixed("LocalDate of(int, int, int)", |_, a| {
            done(Temporal::Date(Date::new(a[0].to_i64(), a[1].to_i64(), a[2].to_i64())?))
        })
        .fixed("LocalDate ofEpochDay(long)", |_, a| {
            done(Temporal::Date(Date::from_epoch_day(Field::EpochDay.check(a[0].to_i64())?)?))
        })
        .fixed("LocalDate ofYearDay(int, int)", |_, a| {
            done(Temporal::Date(Date::from_year_day(Field::Year.check(a[0].to_i64())?, a[1].to_i64())?))
        })
        .constant("LocalDate MIN", || Value::obj(Temporal::Date(Date { year: -MAX_YEAR, month: 1, day: 1 })))
        .constant("LocalDate MAX", || Value::obj(Temporal::Date(Date { year: MAX_YEAR, month: 12, day: 31 })))
        .method("Month getMonth()", month_of)
        .method("DayOfWeek getDayOfWeek()", weekday_of)
        .method("LocalDateTime atStartOfDay()", |_, a| {
            done(Temporal::DateTime(DateTime { date: day(&a[0])?, time: Time(0) }))
        })
        .method("ZonedDateTime atStartOfDay(ZoneId)", |_, a| {
            let start = DateTime { date: day(&a[0])?, time: Time(0) };
            Temporal::local_at_zone(start, zone_of(&a[1])?.clone(), None).and_then(done)
        })
        .method("LocalDateTime atTime(LocalTime)", |_, a| {
            done(Temporal::DateTime(DateTime { date: day(&a[0])?, time: time_of_day(&a[1])? }))
        })
        .method("LocalDateTime atTime(int, int)", at_time)
        .method("LocalDateTime atTime(int, int, int)", at_time)
        .method("LocalDateTime atTime(int, int, int, int)", at_time)
        .method("Period until(ChronoLocalDate)", |_, a| spans::between(day(&a[0])?, day(&a[1])?));
}

fn at_time(_: &mut Vm, a: &[Value]) -> Result {
    done(Temporal::DateTime(DateTime { date: day(&a[0])?, time: read_time(&a[1..])? }))
}

/// Hour, minute, and second and nanosecond if they are given.
fn read_time(a: &[Value]) -> Result<Time> {
    let number = |at: usize| a.get(at).map_or(0, Value::to_i64);
    Time::new(number(0), number(1), number(2), number(3))
}

fn install_times(b: &mut Builder) {
    let time: super::Native = |_, a| done(Temporal::Time(read_time(a)?));
    let members = moving!(b LOCAL_TIME "LocalTime" Hours Minutes Seconds Nanos);
    let members = reading!(members, LOCAL_TIME "LocalTime" "ISO_LOCAL_TIME");
    let members = getters!(members, "getHour" HourOfDay "getMinute" MinuteOfHour "getSecond" SecondOfMinute "getNano" NanoOfSecond "toSecondOfDay" SecondOfDay);
    let members = setters!(members, "LocalTime" "withHour" HourOfDay "withMinute" MinuteOfHour "withSecond" SecondOfMinute "withNano" NanoOfSecond);
    comparing!(members, "LocalTime")
        .fixed("LocalTime of(int, int)", time)
        .fixed("LocalTime of(int, int, int)", time)
        .fixed("LocalTime of(int, int, int, int)", time)
        .fixed("LocalTime ofNanoOfDay(long)", |_, a| {
            done(Temporal::Time(Time(Field::NanoOfDay.check(a[0].to_i64())?)))
        })
        .fixed("LocalTime ofSecondOfDay(long)", |_, a| {
            done(Temporal::Time(Time(Field::SecondOfDay.check(a[0].to_i64())? * 1_000_000_000)))
        })
        .constant("LocalTime MIN", || Value::obj(Temporal::Time(Time(0))))
        .constant("LocalTime MIDNIGHT", || Value::obj(Temporal::Time(Time(0))))
        .constant("LocalTime NOON", || Value::obj(Temporal::Time(Time(DAY_NANOS / 2))))
        .constant("LocalTime MAX", || Value::obj(Temporal::Time(Time(DAY_NANOS - 1))))
        .method("String format(DateTimeFormatter)", formatted)
        .method("LocalDateTime atDate(LocalDate)", |_, a| {
            done(Temporal::DateTime(DateTime { date: day(&a[1])?, time: time_of_day(&a[0])? }))
        })
        .method("long toNanoOfDay()", |_, a| Ok(Value::Long(time_of_day(&a[0])?.0)))
        .method("LocalTime truncatedTo(TemporalUnit)", truncated);
}

fn install_date_times(b: &mut Builder) {
    b.class(types::CHRONO_LOCAL_DATE_TIME)
        .method("String format(DateTimeFormatter)", formatted)
        .method("int compareTo(ChronoLocalDateTime)", compared)
        .method("boolean isAfter(ChronoLocalDateTime)", after)
        .method("boolean isBefore(ChronoLocalDateTime)", before)
        .method("boolean isEqual(ChronoLocalDateTime)", equal)
        .method("long toEpochSecond(ZoneOffset)", |_, a| {
            Ok(Value::Long(local(&a[0])?.seconds() - zone_offset(&a[1])? as i64))
        })
        .method("Instant toInstant(ZoneOffset)", |_, a| {
            let at = local(&a[0])?;
            done(Temporal::Instant(Instant::new(at.seconds() - zone_offset(&a[1])? as i64, at.time.nano())?))
        })
        .method("LocalTime toLocalTime()", to_time);
    let of: super::Native = |_, a| {
        let date = Date::new(a[0].to_i64(), a[1].to_i64(), a[2].to_i64())?;
        done(Temporal::DateTime(DateTime { date, time: read_time(&a[3..])? }))
    };
    let members =
        moving!(b LOCAL_DATE_TIME "LocalDateTime" Nanos Seconds Minutes Hours Days Weeks Months Years);
    let members = reading!(members, LOCAL_DATE_TIME "LocalDateTime" "ISO_LOCAL_DATE_TIME");
    let members = getters!(members, "getDayOfMonth" DayOfMonth "getDayOfYear" DayOfYear "getMonthValue" MonthOfYear "getYear" Year "getHour" HourOfDay "getMinute" MinuteOfHour "getSecond" SecondOfMinute "getNano" NanoOfSecond);
    setters!(members, "LocalDateTime" "withDayOfMonth" DayOfMonth "withDayOfYear" DayOfYear "withMonth" MonthOfYear "withYear" Year "withHour" HourOfDay "withMinute" MinuteOfHour "withSecond" SecondOfMinute "withNano" NanoOfSecond)
        .fixed("LocalDateTime of(LocalDate, LocalTime)", |_, a| {
            done(Temporal::DateTime(DateTime { date: day(&a[0])?, time: time_of_day(&a[1])? }))
        })
        .fixed("LocalDateTime of(int, int, int, int, int)", of)
        .fixed("LocalDateTime of(int, int, int, int, int, int)", of)
        .fixed("LocalDateTime of(int, int, int, int, int, int, int)", of)
        .fixed("LocalDateTime ofEpochSecond(long, int, ZoneOffset)", |_, a| {
            let nanos = Field::NanoOfSecond.check(a[1].to_i64())?;
            let seconds = a[0].to_i64().checked_add(zone_offset(&a[2])? as i64);
            let seconds = seconds.ok_or_else(crate::time::calendar::overflow)?;
            done(Temporal::DateTime(DateTime::from_seconds(seconds, nanos as u32)?))
        })
        .fixed("LocalDateTime ofInstant(Instant, ZoneId)", |_, a| {
            let at = Temporal::at_zone(instant(&a[0])?, zone_of(&a[1])?.clone())?;
            at.to_class(types::LOCAL_DATE_TIME).and_then(done)
        })
        .constant("LocalDateTime MIN", || Value::obj(Temporal::DateTime(earliest())))
        .constant("LocalDateTime MAX", || Value::obj(Temporal::DateTime(latest())))
        .method("Month getMonth()", month_of)
        .method("DayOfWeek getDayOfWeek()", weekday_of)
        .method("LocalDate toLocalDate()", to_date)
        .method("LocalDateTime truncatedTo(TemporalUnit)", truncated)
        .method("ZonedDateTime atZone(ZoneId)", |_, a| {
            Temporal::local_at_zone(local(&a[0])?, zone_of(&a[1])?.clone(), None).and_then(done)
        })
        .method("OffsetDateTime atOffset(ZoneOffset)", |_, a| {
            done(Temporal::Offset(local(&a[0])?, zone_offset(&a[1])?))
        });
}

fn earliest() -> DateTime {
    DateTime { date: Date { year: -MAX_YEAR, month: 1, day: 1 }, time: Time(0) }
}

fn latest() -> DateTime {
    DateTime { date: Date { year: MAX_YEAR, month: 12, day: 31 }, time: Time(DAY_NANOS - 1) }
}

/// Getters of the date library Elasticsearch once had. They are still there,
/// to say what took their place.
macro_rules! gone {
    ($members:expr, $($name:literal $instead:literal)*) => {
        $members$(.method(concat!("int ", $name, "()"), |_, _| {
            Err(unsupported(concat!("[", $name, "] is no longer available; use [", $instead, "] instead")))
        }))*
    };
}

fn install_zoned(b: &mut Builder) {
    b.class(types::CHRONO_ZONED_DATE_TIME)
        .method("String format(DateTimeFormatter)", formatted)
        .method("int compareTo(ChronoZonedDateTime)", compared)
        .method("boolean isAfter(ChronoZonedDateTime)", after)
        .method("boolean isBefore(ChronoZonedDateTime)", before)
        .method("boolean isEqual(ChronoZonedDateTime)", equal)
        .method("ZoneOffset getOffset()", |_, a| {
            Ok(Value::obj(Zone::Offset(own(&a[0])?.offset().unwrap_or(0))))
        })
        .method("ZoneId getZone()", |_, a| Ok(own(&a[0])?.zone().map_or(Value::Null, Value::obj)))
        .method("long toEpochSecond()", epoch_second)
        .method("Instant toInstant()", to_instant)
        .method("LocalTime toLocalTime()", to_time);
    let members =
        moving!(b ZONED_DATE_TIME "ZonedDateTime" Nanos Seconds Minutes Hours Days Weeks Months Years);
    let members = reading!(members, ZONED_DATE_TIME "ZonedDateTime" "ISO_ZONED_DATE_TIME");
    let members = getters!(members, "getDayOfMonth" DayOfMonth "getDayOfYear" DayOfYear "getMonthValue" MonthOfYear "getYear" Year "getHour" HourOfDay "getMinute" MinuteOfHour "getSecond" SecondOfMinute "getNano" NanoOfSecond);
    let members = setters!(members, "ZonedDateTime" "withDayOfMonth" DayOfMonth "withDayOfYear" DayOfYear "withMonth" MonthOfYear "withYear" Year "withHour" HourOfDay "withMinute" MinuteOfHour "withSecond" SecondOfMinute "withNano" NanoOfSecond);
    let members = gone! {
        members,
        "getCenturyOfEra" "get(ChronoField.YEAR_OF_ERA) / 100"
        "getEra" "get(ChronoField.ERA)"
        "getHourOfDay" "getHour()"
        "getMillisOfDay" "get(ChronoField.MILLI_OF_DAY)"
        "getMillisOfSecond" "get(ChronoField.MILLI_OF_SECOND)"
        "getMinuteOfDay" "get(ChronoField.MINUTE_OF_DAY)"
        "getMinuteOfHour" "getMinute()"
        "getMonthOfYear" "getMonthValue()"
        "getSecondOfDay" "get(ChronoField.SECOND_OF_DAY)"
        "getSecondOfMinute" "getSecond()"
        "getWeekOfWeekyear" "get(IsoFields.WEEK_OF_WEEK_BASED_YEAR)"
        "getWeekyear" "get(IsoFields.WEEK_BASED_YEAR)"
        "getYearOfCentury" "get(ChronoField.YEAR_OF_ERA) % 100"
        "getYearOfEra" "get(ChronoField.YEAR_OF_ERA)"
    };
    members
        .fixed("ZonedDateTime of(LocalDate, LocalTime, ZoneId)", |_, a| {
            let at = DateTime { date: day(&a[0])?, time: time_of_day(&a[1])? };
            Temporal::local_at_zone(at, zone_of(&a[2])?.clone(), None).and_then(done)
        })
        .fixed("ZonedDateTime of(LocalDateTime, ZoneId)", |_, a| {
            Temporal::local_at_zone(local(&a[0])?, zone_of(&a[1])?.clone(), None).and_then(done)
        })
        .fixed("ZonedDateTime of(int, int, int, int, int, int, int, ZoneId)", |_, a| {
            let date = Date::new(a[0].to_i64(), a[1].to_i64(), a[2].to_i64())?;
            let at = DateTime { date, time: read_time(&a[3..7])? };
            Temporal::local_at_zone(at, zone_of(&a[7])?.clone(), None).and_then(done)
        })
        .fixed("ZonedDateTime ofInstant(Instant, ZoneId)", |_, a| {
            Temporal::at_zone(instant(&a[0])?, zone_of(&a[1])?.clone()).and_then(done)
        })
        .fixed("ZonedDateTime ofInstant(LocalDateTime, ZoneOffset, ZoneId)", |_, a| {
            let at = Temporal::Offset(local(&a[0])?, zone_offset(&a[1])?);
            let at = at.instant()?.ok_or_else(|| null_pointer("instant"))?;
            Temporal::at_zone(at, zone_of(&a[2])?.clone()).and_then(done)
        })
        .fixed("ZonedDateTime ofLocal(LocalDateTime, ZoneId, ZoneOffset)", |_, a| {
            let preferred = if a[2].is_null() { None } else { Some(zone_offset(&a[2])?) };
            Temporal::local_at_zone(local(&a[0])?, zone_of(&a[1])?.clone(), preferred).and_then(done)
        })
        .fixed("ZonedDateTime ofStrict(LocalDateTime, ZoneOffset, ZoneId)", |_, a| {
            let (at, offset, zone) = (local(&a[0])?, zone_offset(&a[1])?, zone_of(&a[2])?);
            let (resolved, found) = zone.resolve(at, Some(offset))?;
            if resolved != at {
                return Err(date_time(format!(
                    "LocalDateTime '{at}' does not exist in zone '{}' due to a gap in the local time-line, \
                     typically caused by daylight savings",
                    zone.id()
                )));
            }
            if found != offset {
                return Err(date_time(format!(
                    "ZoneOffset '{}' is not valid for LocalDateTime '{at}' in zone '{}'",
                    crate::time::zone::show_offset(offset),
                    zone.id()
                )));
            }
            done(Temporal::Zoned(at, offset, zone.clone()))
        })
        .method("Month getMonth()", month_of)
        .method("DayOfWeek getDayOfWeek()", weekday_of)
        .method("DayOfWeek getDayOfWeekEnum()", weekday_of)
        .method("LocalDate toLocalDate()", to_date)
        .method("LocalDateTime toLocalDateTime()", to_local)
        .method("OffsetDateTime toOffsetDateTime()", |_, a| from(a, types::OFFSET_DATE_TIME))
        .method("ZonedDateTime truncatedTo(TemporalUnit)", truncated)
        .method("ZonedDateTime withEarlierOffsetAtOverlap()", |_, a| at_overlap(a, false))
        .method("ZonedDateTime withLaterOffsetAtOverlap()", |_, a| at_overlap(a, true))
        .method("ZonedDateTime withFixedOffsetZone()", |_, a| match own(&a[0])? {
            Temporal::Zoned(at, offset, _) => done(Temporal::Zoned(*at, *offset, Zone::Offset(*offset))),
            _ => Ok(a[0].clone()),
        })
        .method("ZonedDateTime withZoneSameInstant(ZoneId)", |_, a| {
            Temporal::at_zone(instant(&a[0])?, zone_of(&a[1])?.clone()).and_then(done)
        })
        .method("ZonedDateTime withZoneSameLocal(ZoneId)", |_, a| {
            let at = own(&a[0])?;
            Temporal::local_at_zone(local(&a[0])?, zone_of(&a[1])?.clone(), at.offset()).and_then(done)
        });
}

fn at_overlap(a: &[Value], later: bool) -> Result {
    match own(&a[0])? {
        Temporal::Zoned(at, _, zone) => match zone.at_overlap(*at, later) {
            Some(offset) => done(Temporal::Zoned(*at, offset, zone.clone())),
            None => Ok(a[0].clone()),
        },
        _ => Ok(a[0].clone()),
    }
}

fn install_offset(b: &mut Builder) {
    let members =
        moving!(b OFFSET_DATE_TIME "OffsetDateTime" Nanos Seconds Minutes Hours Days Weeks Months Years);
    let members = reading!(members, OFFSET_DATE_TIME "OffsetDateTime" "ISO_OFFSET_DATE_TIME");
    let members = getters!(members, "getDayOfMonth" DayOfMonth "getDayOfYear" DayOfYear "getMonthValue" MonthOfYear "getYear" Year "getHour" HourOfDay "getMinute" MinuteOfHour "getSecond" SecondOfMinute "getNano" NanoOfSecond);
    let members = setters!(members, "OffsetDateTime" "withDayOfMonth" DayOfMonth "withDayOfYear" DayOfYear "withMonth" MonthOfYear "withYear" Year "withHour" HourOfDay "withMinute" MinuteOfHour "withSecond" SecondOfMinute "withNano" NanoOfSecond);
    comparing!(members, "OffsetDateTime")
        .fixed("OffsetDateTime of(LocalDate, LocalTime, ZoneOffset)", |_, a| {
            let at = DateTime { date: day(&a[0])?, time: time_of_day(&a[1])? };
            done(Temporal::Offset(at, zone_offset(&a[2])?))
        })
        .fixed("OffsetDateTime of(LocalDateTime, ZoneOffset)", |_, a| {
            done(Temporal::Offset(local(&a[0])?, zone_offset(&a[1])?))
        })
        .fixed("OffsetDateTime of(int, int, int, int, int, int, int, ZoneOffset)", |_, a| {
            let date = Date::new(a[0].to_i64(), a[1].to_i64(), a[2].to_i64())?;
            done(Temporal::Offset(DateTime { date, time: read_time(&a[3..7])? }, zone_offset(&a[7])?))
        })
        .fixed("OffsetDateTime ofInstant(Instant, ZoneId)", |_, a| {
            Temporal::at_zone(instant(&a[0])?, zone_of(&a[1])?.clone())?
                .to_class(types::OFFSET_DATE_TIME)
                .and_then(done)
        })
        .constant("OffsetDateTime MIN", || Value::obj(Temporal::Offset(earliest(), 64_800)))
        .constant("OffsetDateTime MAX", || Value::obj(Temporal::Offset(latest(), -64_800)))
        .method("boolean isEqual(OffsetDateTime)", equal)
        .method("String format(DateTimeFormatter)", formatted)
        .method("Month getMonth()", month_of)
        .method("DayOfWeek getDayOfWeek()", weekday_of)
        .method("ZoneOffset getOffset()", |_, a| {
            Ok(Value::obj(Zone::Offset(own(&a[0])?.offset().unwrap_or(0))))
        })
        .method("long toEpochSecond()", epoch_second)
        .method("Instant toInstant()", to_instant)
        .method("LocalDate toLocalDate()", to_date)
        .method("LocalDateTime toLocalDateTime()", to_local)
        .method("LocalTime toLocalTime()", to_time)
        .method("ZonedDateTime toZonedDateTime()", |_, a| from(a, types::ZONED_DATE_TIME))
        .method("OffsetDateTime truncatedTo(TemporalUnit)", truncated)
        .method("ZonedDateTime atZoneSameInstant(ZoneId)", |_, a| {
            Temporal::at_zone(instant(&a[0])?, zone_of(&a[1])?.clone()).and_then(done)
        })
        .method("ZonedDateTime atZoneSimilarLocal(ZoneId)", |_, a| {
            Temporal::local_at_zone(local(&a[0])?, zone_of(&a[1])?.clone(), own(&a[0])?.offset())
                .and_then(done)
        })
        .method("OffsetDateTime withOffsetSameInstant(ZoneOffset)", |_, a| {
            let at = Temporal::at_zone(instant(&a[0])?, Zone::Offset(zone_offset(&a[1])?))?;
            at.to_class(types::OFFSET_DATE_TIME).and_then(done)
        })
        .method("OffsetDateTime withOffsetSameLocal(ZoneOffset)", |_, a| {
            done(Temporal::Offset(local(&a[0])?, zone_offset(&a[1])?))
        });
}

fn install_instant(b: &mut Builder) {
    let members = moving!(b INSTANT "Instant" Nanos Millis Seconds);
    comparing!(members, "Instant")
        .fixed("Instant from(TemporalAccessor)", |_, a| from(a, types::INSTANT))
        .fixed("Instant ofEpochMilli(long)", |_, a| {
            done(Temporal::Instant(Instant::from_millis(a[0].to_i64())))
        })
        .fixed("Instant ofEpochSecond(long)", |_, a| done(Temporal::Instant(Instant::new(a[0].to_i64(), 0)?)))
        .fixed("Instant ofEpochSecond(long, long)", |_, a| {
            done(Temporal::Instant(Instant::new(a[0].to_i64(), a[1].to_i64())?))
        })
        .fixed("Instant parse(CharSequence)", |_, a| parsed(a, types::INSTANT, "ISO_INSTANT"))
        .constant("Instant EPOCH", || Value::obj(Temporal::Instant(Instant { seconds: 0, nanos: 0 })))
        .constant("Instant MIN", || {
            Value::obj(Temporal::Instant(Instant { seconds: Instant::MIN, nanos: 0 }))
        })
        .constant("Instant MAX", || {
            Value::obj(Temporal::Instant(Instant { seconds: Instant::MAX, nanos: 999_999_999 }))
        })
        .method("ZonedDateTime atZone(ZoneId)", |_, a| {
            Temporal::at_zone(instant(&a[0])?, zone_of(&a[1])?.clone()).and_then(done)
        })
        .method("OffsetDateTime atOffset(ZoneOffset)", |_, a| {
            let at = Temporal::at_zone(instant(&a[0])?, Zone::Offset(zone_offset(&a[1])?))?;
            at.to_class(types::OFFSET_DATE_TIME).and_then(done)
        })
        .method("long getEpochSecond()", epoch_second)
        .method("int getNano()", |_, a| Ok(Value::Int(instant(&a[0])?.nanos as i32)))
        .method("Instant truncatedTo(TemporalUnit)", truncated);
}

fn install_months_and_years(b: &mut Builder) {
    let members = moving!(b YEAR "Year" Years);
    let members = reading!(members, YEAR "Year" "");
    let members = getters!(members, "getValue" Year);
    comparing!(members, "Year")
        .fixed("Year of(int)", |_, a| done(Temporal::Year(Field::Year.check(a[0].to_i64())? as i32)))
        .fixed("boolean isLeap(long)", |_, a| Ok(Value::Bool(crate::time::calendar::is_leap(a[0].to_i64()))))
        .fixed("Year parse(CharSequence)", |_, a| {
            let formatter = Formatter::pattern("u")?;
            formatter.parse_as(chars(&a[0])?.as_str(), types::YEAR).and_then(done)
        })
        .constant("int MAX_VALUE", || Value::Int(MAX_YEAR))
        .constant("int MIN_VALUE", || Value::Int(-MAX_YEAR))
        .method("String format(DateTimeFormatter)", formatted)
        .method("boolean isLeap()", leap)
        .method("int length()", length_of_year)
        .method("LocalDate atDay(int)", |_, a| {
            done(Temporal::Date(Date::from_year_day(own(&a[0])?.get(Field::Year)?, a[1].to_i64())?))
        })
        .method("YearMonth atMonth(int)", |_, a| {
            year_month(own(&a[0])?.get(Field::Year)?, a[1].to_i64()).and_then(done)
        });
    let members = moving!(b YEAR_MONTH "YearMonth" Months Years);
    let members = reading!(members, YEAR_MONTH "YearMonth" "");
    let members = getters!(members, "getMonthValue" MonthOfYear "getYear" Year);
    let members = setters!(members, "YearMonth" "withMonth" MonthOfYear "withYear" Year);
    comparing!(members, "YearMonth")
        .fixed("YearMonth of(int, int)", |_, a| year_month(a[0].to_i64(), a[1].to_i64()).and_then(done))
        .fixed("YearMonth parse(CharSequence)", |_, a| {
            let formatter = Formatter::pattern("uuuu-MM")?;
            formatter.parse_as(chars(&a[0])?.as_str(), types::YEAR_MONTH).and_then(done)
        })
        .method("String format(DateTimeFormatter)", formatted)
        .method("Month getMonth()", month_of)
        .method("LocalDate atDay(int)", |_, a| {
            let (year, month) = year_and_month(&a[0])?;
            done(Temporal::Date(Date::new(year, month, a[1].to_i64())?))
        })
        .method("LocalDate atEndOfMonth()", |_, a| {
            let (year, month) = year_and_month(&a[0])?;
            done(Temporal::Date(Date::new(year, month, month_length(year, month as u8) as i64)?))
        })
        .method("boolean isLeapYear()", leap)
        .method("boolean isValidDay(int)", |_, a| {
            let (year, month) = year_and_month(&a[0])?;
            Ok(Value::Bool((1..=month_length(year, month as u8) as i64).contains(&a[1].to_i64())))
        })
        .method("int lengthOfMonth()", |_, a| {
            let (year, month) = year_and_month(&a[0])?;
            Ok(Value::Int(month_length(year, month as u8) as i32))
        })
        .method("int lengthOfYear()", length_of_year);
}

fn year_and_month(value: &Value) -> Result<(i64, i64)> {
    let at = own(value)?;
    Ok((at.get(Field::Year)?, at.get(Field::MonthOfYear)?))
}

/// The name of a day or month in a style, such as `Mon`.
fn display_name(a: &[Value], field: Field) -> Result {
    let value = own(&a[0])?.get(field)?;
    let style = a[1].as_obj::<TextStyle>().copied().unwrap_or(TextStyle(0));
    let name = match style.style() {
        // Without a language, a month has no letter of its own.
        Style::Narrow if field == Field::MonthOfYear => Some(value.to_string()),
        style => names::name(field, value, style),
    };
    Ok(name.map_or(Value::Null, Value::str))
}

/// Goes round the days of a week or the months of a year.
fn turned(a: &[Value], field: Field, sign: i64) -> Result<i64> {
    let count = field.range().1;
    Ok((own(&a[0])?.get(field)? - 1 + sign * (a[1].to_i64() % count)).rem_euclid(count) + 1)
}

fn install_weekdays_and_months(b: &mut Builder) {
    macro_rules! constants {
        ($members:expr, $class:literal $variant:ident $($name:literal $number:literal)*) => {
            $members$(.constant(concat!($class, " ", $name), || Value::obj(Temporal::$variant($number))))*
        };
    }
    constants!(b.class(types::DAY_OF_WEEK), "DayOfWeek" Weekday "MONDAY" 1 "TUESDAY" 2 "WEDNESDAY" 3 "THURSDAY" 4 "FRIDAY" 5 "SATURDAY" 6 "SUNDAY" 7)
        .fixed("DayOfWeek from(TemporalAccessor)", |_, a| from(a, types::DAY_OF_WEEK))
        .fixed("DayOfWeek of(int)", |_, a| match a[0].to_i32() {
            number @ 1..=7 => done(Temporal::Weekday(number as u8)),
            other => Err(date_time(format!("Invalid value for DayOfWeek: {other}"))),
        })
        .fixed("DayOfWeek valueOf(String)", |_, a| {
            enum_value(types::DAY_OF_WEEK, WEEKDAYS.iter().copied(), &a[0], |at| Value::obj(Temporal::Weekday(at as u8 + 1)))
        })
        .fixed("DayOfWeek[] values()", |_, _| {
            let all = (1..=7).map(|n| Value::obj(Temporal::Weekday(n))).collect();
            Ok(Value::array(ty::class(types::DAY_OF_WEEK), all))
        })
        .method("String getDisplayName(TextStyle, Locale)", |_, a| display_name(a, Field::DayOfWeek))
        .method("int getValue()", |_, a| part(a, Field::DayOfWeek))
        .method("DayOfWeek plus(long)", |_, a| done(Temporal::Weekday(turned(a, Field::DayOfWeek, 1)? as u8)))
        .method("DayOfWeek minus(long)", |_, a| done(Temporal::Weekday(turned(a, Field::DayOfWeek, -1)? as u8)));
    constants!(b.class(types::MONTH), "Month" Month "JANUARY" 1 "FEBRUARY" 2 "MARCH" 3 "APRIL" 4 "MAY" 5 "JUNE" 6 "JULY" 7 "AUGUST" 8 "SEPTEMBER" 9 "OCTOBER" 10 "NOVEMBER" 11 "DECEMBER" 12)
        .fixed("Month from(TemporalAccessor)", |_, a| from(a, types::MONTH))
        .fixed("Month of(int)", |_, a| match a[0].to_i32() {
            number @ 1..=12 => done(Temporal::Month(number as u8)),
            other => Err(date_time(format!("Invalid value for MonthOfYear: {other}"))),
        })
        .fixed("Month valueOf(String)", |_, a| {
            enum_value(types::MONTH, MONTHS.iter().copied(), &a[0], |at| Value::obj(Temporal::Month(at as u8 + 1)))
        })
        .fixed("Month[] values()", |_, _| {
            let all = (1..=12).map(|n| Value::obj(Temporal::Month(n))).collect();
            Ok(Value::array(ty::class(types::MONTH), all))
        })
        .method("String getDisplayName(TextStyle, Locale)", |_, a| display_name(a, Field::MonthOfYear))
        .method("int getValue()", |_, a| part(a, Field::MonthOfYear))
        .method("Month plus(long)", |_, a| done(Temporal::Month(turned(a, Field::MonthOfYear, 1)? as u8)))
        .method("Month minus(long)", |_, a| done(Temporal::Month(turned(a, Field::MonthOfYear, -1)? as u8)))
        .method("Month firstMonthOfQuarter()", |_, a| {
            done(Temporal::Month(((own(&a[0])?.get(Field::MonthOfYear)? - 1) / 3 * 3 + 1) as u8))
        })
        .method("int firstDayOfYear(boolean)", |_, a| {
            let month = own(&a[0])?.get(Field::MonthOfYear)?;
            let year = if a[1].truth() { 2024 } else { 2023 };
            Ok(Value::Int(Date::new(year, month, 1)?.day_of_year() as i32))
        })
        .method("int length(boolean)", |_, a| {
            let year = if a[1].truth() { 2024 } else { 2023 };
            Ok(Value::Int(month_length(year, own(&a[0])?.get(Field::MonthOfYear)? as u8) as i32))
        })
        .method("int maxLength()", |_, a| {
            Ok(Value::Int(month_length(2024, own(&a[0])?.get(Field::MonthOfYear)? as u8) as i32))
        })
        .method("int minLength()", |_, a| {
            Ok(Value::Int(month_length(2023, own(&a[0])?.get(Field::MonthOfYear)? as u8) as i32))
        });
}

/// `TextStyle`, by its place among the six there are: full, short and narrow,
/// each followed by its form for a name standing alone.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct TextStyle(pub usize);

const STYLES: [&str; 6] =
    ["FULL", "FULL_STANDALONE", "SHORT", "SHORT_STANDALONE", "NARROW", "NARROW_STANDALONE"];

impl TextStyle {
    pub fn style(self) -> Style {
        [Style::Full, Style::Short, Style::Narrow][self.0 / 2]
    }
}

impl Object for TextStyle {
    fn class(&self) -> ClassId {
        types::TEXT_STYLE
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(STYLES[self.0])
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<TextStyle>() == Some(self)
    }
}

pub(super) fn style_name(value: &Value) -> Option<(&'static str, i32)> {
    value.as_obj::<TextStyle>().map(|style| (STYLES[style.0], style.0 as i32))
}

pub(super) fn install_styles(b: &mut Builder) {
    macro_rules! constants {
        ($members:expr, $($name:literal $at:literal)*) => {
            $members$(.constant(concat!("TextStyle ", $name), || Value::obj(TextStyle($at))))*
        };
    }
    constants!(b.class(types::TEXT_STYLE), "FULL" 0 "FULL_STANDALONE" 1 "SHORT" 2 "SHORT_STANDALONE" 3 "NARROW" 4 "NARROW_STANDALONE" 5)
        .fixed("TextStyle valueOf(String)", |_, a| {
            enum_value(types::TEXT_STYLE, STYLES.iter().copied(), &a[0], |at| Value::obj(TextStyle(at)))
        })
        .fixed("TextStyle[] values()", |_, _| {
            Ok(Value::array(ty::class(types::TEXT_STYLE), (0..6).map(|at| Value::obj(TextStyle(at))).collect()))
        })
        .method("TextStyle asNormal()", |_, a| Ok(Value::obj(TextStyle(style_at(&a[0]) & !1))))
        .method("TextStyle asStandalone()", |_, a| Ok(Value::obj(TextStyle(style_at(&a[0]) | 1))))
        .method("boolean isStandalone()", |_, a| Ok(Value::Bool(style_at(&a[0]) & 1 == 1)));
}

fn style_at(value: &Value) -> usize {
    value.as_obj::<TextStyle>().map_or(0, |style| style.0)
}

// Fields and units.

impl Object for Field {
    fn class(&self) -> ClassId {
        if self.is_chrono() { types::CHRONO_FIELD } else { types::TEMPORAL_FIELD }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(self.name())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Field>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        *self as i32
    }
}

impl Object for Unit {
    fn class(&self) -> ClassId {
        match self {
            Unit::QuarterYears | Unit::WeekBasedYears => types::TEMPORAL_UNIT,
            _ => types::CHRONO_UNIT,
        }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(self.name())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Unit>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        *self as i32
    }
}

/// `ValueRange`: the upper end may vary.
struct Range {
    low: i64,
    high: i64,
    shown: String,
}

impl Object for Range {
    fn class(&self) -> ClassId {
        types::VALUE_RANGE
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&format!("{} - {}", self.low, self.shown))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Range>().is_some_and(|other| self.low == other.low && self.shown == other.shown)
    }
}

impl Range {
    fn of(field: Field) -> Range {
        let (low, high) = field.range();
        Range { low, high, shown: highest(field.name(), high) }
    }

    /// The range at a point in time: a February has 28 or 29 days.
    fn at(at: &Temporal, field: Field) -> Range {
        let high = match (field, at.date()) {
            (Field::DayOfMonth, Some(date)) => date.length_of_month(),
            (Field::DayOfYear, Some(date)) => 365 + i64::from(date.is_leap()),
            (Field::AlignedWeekOfMonth, Some(date)) => (date.length_of_month() + 6) / 7,
            _ => return Range::of(field),
        };
        Range { low: 1, high, shown: high.to_string() }
    }
}

fn range(value: &Value) -> Result<&Range> {
    value.as_obj::<Range>().ok_or_else(|| wrong_class(value, ty::class(types::VALUE_RANGE)))
}

fn install_fields(b: &mut Builder) {
    b.class(types::TEMPORAL_FIELD)
        .method("Temporal adjustInto(Temporal, long)", |vm, a| {
            with_field(vm, &[a[1].clone(), a[0].clone(), a[2].clone()])
        })
        .method("TemporalUnit getBaseUnit()", |_, a| Ok(Value::obj(field(&a[0])?.units().0)))
        .method("TemporalUnit getRangeUnit()", |_, a| Ok(Value::obj(field(&a[0])?.units().1)))
        .method("long getFrom(TemporalAccessor)", |_, a| {
            get(&[a[1].clone(), a[0].clone()], false).map(Value::Long)
        })
        .method("boolean isSupportedBy(TemporalAccessor)", |_, a| {
            Ok(Value::Bool(own(&a[1])?.find(field(&a[0])?)?.is_some()))
        })
        .method("boolean isDateBased()", |_, a| Ok(Value::Bool(field(&a[0])?.is_date())))
        .method("boolean isTimeBased()", |_, a| Ok(Value::Bool(field(&a[0])?.is_time())))
        .method("ValueRange range()", |_, a| Ok(Value::obj(Range::of(field(&a[0])?))))
        .method("ValueRange rangeRefinedBy(TemporalAccessor)", |_, a| {
            Ok(Value::obj(Range::at(own(&a[1])?, field(&a[0])?)))
        });
    macro_rules! constants {
        ($members:expr, $class:literal $($name:literal $field:ident)*) => {
            $members$(.constant(concat!($class, " ", $name), || Value::obj(Field::$field)))*
        };
    }
    let members = constants! {
        b.class(types::CHRONO_FIELD), "ChronoField"
        "NANO_OF_SECOND" NanoOfSecond "NANO_OF_DAY" NanoOfDay
        "MICRO_OF_SECOND" MicroOfSecond "MICRO_OF_DAY" MicroOfDay
        "MILLI_OF_SECOND" MilliOfSecond "MILLI_OF_DAY" MilliOfDay
        "SECOND_OF_MINUTE" SecondOfMinute "SECOND_OF_DAY" SecondOfDay
        "MINUTE_OF_HOUR" MinuteOfHour "MINUTE_OF_DAY" MinuteOfDay
        "HOUR_OF_AMPM" HourOfAmPm "CLOCK_HOUR_OF_AMPM" ClockHourOfAmPm
        "HOUR_OF_DAY" HourOfDay "CLOCK_HOUR_OF_DAY" ClockHourOfDay "AMPM_OF_DAY" AmPmOfDay
        "DAY_OF_WEEK" DayOfWeek "ALIGNED_DAY_OF_WEEK_IN_MONTH" AlignedDayOfWeekInMonth
        "ALIGNED_DAY_OF_WEEK_IN_YEAR" AlignedDayOfWeekInYear
        "DAY_OF_MONTH" DayOfMonth "DAY_OF_YEAR" DayOfYear "EPOCH_DAY" EpochDay
        "ALIGNED_WEEK_OF_MONTH" AlignedWeekOfMonth "ALIGNED_WEEK_OF_YEAR" AlignedWeekOfYear
        "MONTH_OF_YEAR" MonthOfYear "PROLEPTIC_MONTH" ProlepticMonth
        "YEAR_OF_ERA" YearOfEra "YEAR" Year "ERA" Era
        "INSTANT_SECONDS" InstantSeconds "OFFSET_SECONDS" OffsetSeconds
    };
    members
        .fixed("ChronoField valueOf(String)", |_, a| {
            let names = chrono_fields().map(Field::constant);
            enum_value(types::CHRONO_FIELD, names, &a[0], |at| Value::obj(Field::ALL[at]))
        })
        .fixed("ChronoField[] values()", |_, _| {
            Ok(Value::array(ty::class(types::CHRONO_FIELD), chrono_fields().map(Value::obj).collect()))
        })
        .method("int checkValidIntValue(long)", |_, a| {
            Ok(Value::Int(field(&a[0])?.check(a[1].to_i64())? as i32))
        })
        .method("long checkValidValue(long)", |_, a| field(&a[0])?.check(a[1].to_i64()).map(Value::Long));
    constants! {
        b.class(types::ISO_FIELDS), "TemporalField"
        "DAY_OF_QUARTER" DayOfQuarter "QUARTER_OF_YEAR" QuarterOfYear
        "WEEK_BASED_YEAR" WeekBasedYear "WEEK_OF_WEEK_BASED_YEAR" WeekOfWeekBasedYear
    }
    .constant("TemporalUnit QUARTER_YEARS", || Value::obj(Unit::QuarterYears))
    .constant("TemporalUnit WEEK_BASED_YEARS", || Value::obj(Unit::WeekBasedYears));
    b.class(types::VALUE_RANGE)
        .method("long getMinimum()", |_, a| Ok(Value::Long(range(&a[0])?.low)))
        .method("long getMaximum()", |_, a| Ok(Value::Long(range(&a[0])?.high)))
        .method("boolean isFixed()", |_, a| Ok(Value::Bool(!range(&a[0])?.shown.contains('/'))))
        .method("boolean isValidValue(long)", |_, a| {
            let range = range(&a[0])?;
            Ok(Value::Bool((range.low..=range.high).contains(&a[1].to_i64())))
        });
}

fn chrono_fields() -> impl Iterator<Item = Field> {
    Field::ALL.iter().copied().filter(|field| field.is_chrono())
}

fn chrono_units() -> impl Iterator<Item = Unit> {
    Unit::ALL.iter().map(|unit| unit.0).filter(|unit| *unit <= Unit::Forever)
}

fn install_units(b: &mut Builder) {
    b.class(types::TEMPORAL_UNIT)
        .method("Temporal addTo(Temporal, long)", |_, a| {
            own(&a[1])?.plus(a[2].to_i64(), unit(&a[0])?).and_then(done)
        })
        .method("long between(Temporal, Temporal)", |_, a| {
            own(&a[1])?.until(own(&a[2])?, unit(&a[0])?).map(Value::Long)
        })
        .method("Duration getDuration()", |_, a| Ok(spans::length(unit(&a[0])?)))
        .method("boolean isDateBased()", |_, a| {
            let unit = unit(&a[0])?;
            Ok(Value::Bool(unit >= Unit::Days && unit != Unit::Forever))
        })
        .method("boolean isDurationEstimated()", |_, a| Ok(Value::Bool(unit(&a[0])? >= Unit::Days)))
        .method("boolean isTimeBased()", |_, a| Ok(Value::Bool(unit(&a[0])? < Unit::Days)));
    macro_rules! constants {
        ($members:expr, $($name:literal $unit:ident)*) => {
            $members$(.constant(concat!("ChronoUnit ", $name), || Value::obj(Unit::$unit)))*
        };
    }
    constants! {
        b.class(types::CHRONO_UNIT),
        "NANOS" Nanos "MICROS" Micros "MILLIS" Millis "SECONDS" Seconds "MINUTES" Minutes "HOURS" Hours
        "HALF_DAYS" HalfDays "DAYS" Days "WEEKS" Weeks "MONTHS" Months "YEARS" Years "DECADES" Decades
        "CENTURIES" Centuries "MILLENNIA" Millennia "ERAS" Eras "FOREVER" Forever
    }
    .fixed("ChronoUnit valueOf(String)", |_, a| {
        enum_value(types::CHRONO_UNIT, chrono_units().map(Unit::constant), &a[0], |at| {
            Value::obj(Unit::ALL[at].0)
        })
    })
    .fixed("ChronoUnit[] values()", |_, _| {
        Ok(Value::array(ty::class(types::CHRONO_UNIT), chrono_units().map(Value::obj).collect()))
    });
}

/// The time now, for classes that begin with it.
pub(super) fn now() -> Instant {
    Instant::from_millis(millis_now())
}
