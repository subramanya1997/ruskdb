//! `BigInteger`, `BigDecimal` and how they round.

use std::cmp::Ordering;

use num_bigint::{BigInt, Sign};
use num_traits::{One, Signed, ToPrimitive, Zero};
use serde_json::value::RawValue;

use super::Builder;
use crate::error::{Result, arithmetic, illegal_argument, null_pointer, number_format};
use crate::meter;
use crate::ops::wrong_class;
use crate::text::{Out, java_double};
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Value};

/// Larger numbers than this are refused. Java would go on until its memory
/// runs out.
const MAX_BITS: u64 = 1 << 18;
const MAX_DIGITS: i64 = 80_000;

/// `java.math.BigInteger`
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Whole(pub BigInt);

/// `java.math.BigDecimal`: a whole number divided by a power of ten.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decimal {
    digits: BigInt,
    scale: i32,
}

/// Checks the size of a result, and charges for the work behind it.
fn sized(number: BigInt) -> Result<BigInt> {
    let bits = number.bits();
    let words = bits as usize / 64;
    meter::work(words * words / 32);
    if bits > MAX_BITS {
        return Err(too_large());
    }
    Ok(number)
}

fn too_large() -> crate::error::Thrown {
    arithmetic(format!("a number has more than {MAX_BITS} bits, which is more than scripts may use"))
}

fn whole(number: BigInt) -> Result {
    let number = sized(number)?;
    meter::reserve(number.bits() as usize / 8)?;
    Ok(Value::obj(Whole(number)))
}

fn decimal(number: Decimal) -> Result {
    let digits = sized(number.digits)?;
    Ok(Value::obj(Decimal { digits, scale: number.scale }))
}

fn ten_to(power: i64) -> Result<BigInt> {
    if power > MAX_DIGITS {
        return Err(too_large());
    }
    sized(BigInt::from(10).pow(u32::try_from(power).unwrap_or(0)))
}

/// How many decimal digits a number has. Zero has one.
fn precision(digits: &BigInt) -> i64 {
    meter::work(digits.bits() as usize / 64);
    if digits.is_zero() { 1 } else { digits.magnitude().to_string().len() as i64 }
}

fn scale_of(scale: i64) -> Result<i32> {
    i32::try_from(scale).map_err(|_| arithmetic(if scale > 0 { "Underflow" } else { "Overflow" }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rounding {
    Up,
    Down,
    Ceiling,
    Floor,
    HalfUp,
    HalfDown,
    HalfEven,
    Unnecessary,
}

const ROUNDINGS: [(Rounding, &str); 8] = [
    (Rounding::Up, "UP"),
    (Rounding::Down, "DOWN"),
    (Rounding::Ceiling, "CEILING"),
    (Rounding::Floor, "FLOOR"),
    (Rounding::HalfUp, "HALF_UP"),
    (Rounding::HalfDown, "HALF_DOWN"),
    (Rounding::HalfEven, "HALF_EVEN"),
    (Rounding::Unnecessary, "UNNECESSARY"),
];

impl Object for Rounding {
    fn class(&self) -> ClassId {
        types::ROUNDING_MODE
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(self.name())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Rounding>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        *self as i32
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        other.as_obj::<Rounding>().map(|other| (*self as i32).cmp(&(*other as i32)))
    }
}

impl Rounding {
    pub fn name(self) -> &'static str {
        ROUNDINGS[self as usize].1
    }
}

pub(crate) fn rounding_name(value: &Value) -> Option<(&'static str, i32)> {
    value.as_obj::<Rounding>().map(|mode| (mode.name(), *mode as i32))
}

/// Divides and rounds to a whole number.
fn divide_rounded(a: &BigInt, by: &BigInt, mode: Rounding) -> Result<BigInt> {
    let (quotient, rest) = (a / by, a % by);
    if rest.is_zero() {
        return Ok(quotient);
    }
    let negative = a.is_negative() != by.is_negative();
    let half = (rest.abs() * 2u8).cmp(&by.abs());
    let away = match mode {
        Rounding::Up => true,
        Rounding::Down => false,
        Rounding::Ceiling => !negative,
        Rounding::Floor => negative,
        Rounding::HalfUp => half.is_ge(),
        Rounding::HalfDown => half.is_gt(),
        Rounding::HalfEven => half.is_gt() || half.is_eq() && quotient.bit(0),
        Rounding::Unnecessary => return Err(arithmetic("Rounding necessary")),
    };
    Ok(match (away, negative) {
        (false, _) => quotient,
        (true, true) => quotient - 1,
        (true, false) => quotient + 1,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MathContext {
    /// Zero for no limit.
    precision: i64,
    mode: Rounding,
}

impl Object for MathContext {
    fn class(&self) -> ClassId {
        types::MATH_CONTEXT
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&format!("precision={} roundingMode={}", self.precision, self.mode.name()))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<MathContext>() == Some(self)
    }
}

const EXACT: MathContext = MathContext { precision: 0, mode: Rounding::HalfUp };

impl Decimal {
    fn new(digits: BigInt, scale: i32) -> Decimal {
        Decimal { digits, scale }
    }

    pub fn read(text: &str) -> Option<Decimal> {
        let (number, exponent) = match text.split_once(['e', 'E']) {
            Some((number, exponent)) => (number, exponent.parse::<i32>().ok()? as i64),
            None => (text, 0),
        };
        let (sign, number) = match number.strip_prefix('-') {
            Some(rest) => ("-", rest),
            None => ("", number.strip_prefix('+').unwrap_or(number)),
        };
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        let digits = format!("{whole}{fraction}");
        if digits.is_empty()
            || digits.len() as i64 > MAX_DIGITS
            || !digits.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        meter::work(digits.len() / 8);
        let scale = i32::try_from(fraction.len() as i64 - exponent).ok()?;
        Some(Decimal::new(format!("{sign}{digits}").parse().ok()?, scale))
    }

    pub fn from_double(v: f64) -> Result<Decimal> {
        Decimal::read(&java_double(v))
            .ok_or_else(|| number_format("Character N is neither a decimal digit number, decimal point, nor \"e\" notation exponential mark."))
    }

    fn to_f64(&self) -> f64 {
        format!("{}e{}", self.digits, -(self.scale as i64)).parse().unwrap_or(f64::NAN)
    }

    /// Both numbers as whole numbers over the same power of ten.
    fn aligned(&self, other: &Decimal) -> Result<(BigInt, BigInt, i32)> {
        let scale = self.scale.max(other.scale);
        Ok((self.digits_at(scale)?, other.digits_at(scale)?, scale))
    }

    fn digits_at(&self, scale: i32) -> Result<BigInt> {
        let more = scale as i64 - self.scale as i64;
        if more == 0 || self.digits.is_zero() {
            return Ok(self.digits.clone());
        }
        sized(&self.digits * ten_to(more)?)
    }

    fn plus(&self, other: &Decimal) -> Result<Decimal> {
        let (a, b, scale) = self.aligned(other)?;
        Ok(Decimal::new(a + b, scale))
    }

    fn negated(&self) -> Decimal {
        Decimal::new(-&self.digits, self.scale)
    }

    fn times(&self, other: &Decimal) -> Result<Decimal> {
        let scale = scale_of(self.scale as i64 + other.scale as i64)?;
        Ok(Decimal::new(sized(&self.digits * &other.digits)?, scale))
    }

    fn compare(&self, other: &Decimal) -> Ordering {
        let order = self.digits.sign().cmp(&other.digits.sign());
        if order.is_ne() || self.digits.is_zero() {
            return order;
        }
        // Sizes first, as numbers may be too far apart to line them up.
        let size = |d: &Decimal| precision(&d.digits) - d.scale as i64;
        let sizes = size(self).cmp(&size(other));
        let sizes = if self.digits.is_negative() { sizes.reverse() } else { sizes };
        sizes.then_with(|| self.aligned(other).map_or(Ordering::Equal, |(a, b, _)| a.cmp(&b)))
    }

    /// Rounds to so many digits.
    fn rounded(self, to: MathContext) -> Result<Decimal> {
        let drop = precision(&self.digits) - to.precision;
        if to.precision == 0 || drop <= 0 {
            return Ok(self);
        }
        let digits = divide_rounded(&self.digits, &ten_to(drop)?, to.mode)?;
        let scale = scale_of(self.scale as i64 - drop)?;
        // Rounding 9.99 up makes one digit too many.
        Decimal::new(digits, scale).rounded(to)
    }

    fn with_scale(&self, scale: i32, mode: Rounding) -> Result<Decimal> {
        let drop = self.scale as i64 - scale as i64;
        if drop <= 0 {
            return Ok(Decimal::new(self.digits_at(scale)?, scale));
        }
        // What is far below the last digit rounds like a tiny rest.
        let drop = drop.min(precision(&self.digits) + 2);
        Ok(Decimal::new(divide_rounded(&self.digits, &ten_to(drop)?, mode)?, scale))
    }

    /// Drops zeros at the end as long as the scale stays above a limit.
    fn stripped(mut self, limit: i64) -> Decimal {
        let ten = BigInt::from(10);
        while self.scale as i64 > limit && !self.digits.is_zero() && (&self.digits % &ten).is_zero() {
            self.digits /= &ten;
            self.scale -= 1;
            meter::work(self.digits.bits() as usize / 512);
        }
        self
    }

    fn divided(&self, by: &Decimal, to: MathContext) -> Result<Decimal> {
        let preferred = self.scale as i64 - by.scale as i64;
        if by.digits.is_zero() {
            return Err(arithmetic(if self.digits.is_zero() {
                "Division undefined"
            } else {
                "Division by zero"
            }));
        }
        if self.digits.is_zero() {
            let scale = preferred.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            return Ok(Decimal::new(BigInt::zero(), scale));
        }
        if to.precision == 0 {
            // The most digits an exact result can have.
            let most = (precision(&self.digits) + (10 * precision(&by.digits) + 2) / 3).min(MAX_DIGITS);
            let exact = MathContext { precision: most, mode: Rounding::Unnecessary };
            let result = self.divided(by, exact).map_err(|error| match &error.message {
                Some(m) if m == "Rounding necessary" => {
                    arithmetic("Non-terminating decimal expansion; no exact representable decimal result.")
                }
                _ => error,
            })?;
            return if preferred > result.scale as i64 {
                result.with_scale(scale_of(preferred)?, Rounding::Unnecessary)
            } else {
                Ok(result)
            };
        }
        // Shift the numbers until the result has the digits wanted.
        let mut shift = to.precision + precision(&by.digits) - precision(&self.digits);
        let mut digits = self.divided_at(by, shift, to.mode);
        let too_long = |digits: &Result<BigInt>| digits.as_ref().is_ok_and(|d| precision(d) > to.precision);
        if digits.is_err() || too_long(&digits) {
            let shorter = self.divided_at(by, shift - 1, to.mode);
            if shorter.as_ref().is_ok_and(|d| precision(d) >= to.precision) || digits.is_err() {
                shift -= 1;
                digits = if shorter.is_err() { digits } else { shorter };
            }
        }
        let result = Decimal::new(digits?, scale_of(preferred + shift)?).rounded(to)?;
        Ok(result.stripped(preferred))
    }

    fn divided_at(&self, by: &Decimal, shift: i64, mode: Rounding) -> Result<BigInt> {
        let (mut a, mut b) = (self.digits.clone(), by.digits.clone());
        if shift >= 0 {
            a *= ten_to(shift)?
        } else {
            b *= ten_to(-shift)?
        }
        divide_rounded(&sized(a)?, &sized(b)?, mode)
    }

    /// The whole part of a division, as `divideToIntegralValue` gives it.
    fn divided_whole(&self, by: &Decimal) -> Result<Decimal> {
        let preferred = (self.scale as i64 - by.scale as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        if by.digits.is_zero() {
            return Err(arithmetic(if self.digits.is_zero() {
                "Division undefined"
            } else {
                "Division by zero"
            }));
        }
        let (a, b, _) = self.aligned(by)?;
        let whole = Decimal::new(a / b, 0);
        if preferred >= 0 {
            whole.with_scale(preferred, Rounding::Unnecessary)
        } else {
            Ok(whole.stripped(preferred as i64))
        }
    }

    fn rest(&self, by: &Decimal) -> Result<Decimal> {
        let whole = self.divided_whole(by)?;
        self.plus(&whole.times(by)?.negated())
    }

    /// The number without its fraction.
    fn whole(&self) -> Result<BigInt> {
        Ok(self.with_scale(0, Rounding::Down)?.digits)
    }

    fn exact(&self) -> Result<BigInt> {
        Ok(self.with_scale(0, Rounding::Unnecessary)?.digits)
    }

    fn plain(&self) -> Result<String> {
        if self.scale <= 0 {
            return Ok(self.digits_at(0)?.to_string());
        }
        if self.scale as i64 > MAX_DIGITS {
            return Err(too_large());
        }
        Ok(self.with_point(self.scale as usize))
    }

    /// Writes the digits with so many of them after the point.
    fn with_point(&self, after: usize) -> String {
        let digits = format!("{:0>1$}", self.digits.magnitude().to_string(), after + 1);
        let (whole, fraction) = digits.split_at(digits.len() - after);
        let sign = if self.digits.is_negative() { "-" } else { "" };
        if after == 0 { format!("{sign}{whole}") } else { format!("{sign}{whole}.{fraction}") }
    }

    /// `toString`, or `toEngineeringString` with exponents of threes.
    fn text(&self, engineering: bool) -> String {
        let digits = self.digits.magnitude().to_string();
        let mut exponent = digits.len() as i64 - 1 - self.scale as i64;
        if self.scale >= 0 && exponent >= -6 {
            return self.with_point(self.scale as usize);
        }
        let sign = if self.digits.is_negative() { "-" } else { "" };
        let mut whole = 1;
        let mut digits = digits;
        if engineering {
            whole = exponent.rem_euclid(3) + 1;
            exponent -= whole - 1;
            if self.digits.is_zero() {
                // Zeros stand for the places that are missing.
                if whole > 1 {
                    digits = "0".repeat(5 - whole as usize);
                    (whole, exponent) = (1, exponent + 3);
                }
            }
            while (digits.len() as i64) < whole {
                digits.push('0');
            }
        }
        let (whole, fraction) = digits.split_at(whole as usize);
        let fraction = if fraction.is_empty() { String::new() } else { format!(".{fraction}") };
        let exponent = if exponent == 0 { String::new() } else { format!("E{exponent:+}") };
        format!("{sign}{whole}{fraction}{exponent}")
    }

    // For `String.format`, which rounds halves up.

    pub fn is_negative(&self) -> bool {
        self.digits.is_negative()
    }

    /// With so many places after the point.
    pub fn fixed(&self, places: usize) -> Result<String> {
        let places = i32::try_from(places).map_err(|_| too_large())?;
        Ok(self.with_scale(places, Rounding::HalfUp)?.with_point(places as usize))
    }

    /// With one digit before the point and so many after it.
    pub fn scientific(&self, places: usize) -> Result<String> {
        let rounded =
            self.clone().rounded(MathContext { precision: places as i64 + 1, mode: Rounding::HalfUp })?;
        let digits = format!("{:0<1$}", rounded.digits.magnitude().to_string(), places + 1);
        let size =
            if rounded.digits.is_zero() { 0 } else { precision(&rounded.digits) - 1 - rounded.scale as i64 };
        let (whole, fraction) = digits.split_at(1);
        let point = if places == 0 { "" } else { "." };
        let sign = if size < 0 { '-' } else { '+' };
        Ok(format!("{whole}{point}{}e{sign}{:02}", &fraction[..places], size.abs()))
    }

    /// The power of ten of the first digit once rounded to so many digits.
    pub fn magnitude_after(&self, digits: usize) -> Result<Option<i64>> {
        let rounded =
            self.clone().rounded(MathContext { precision: digits as i64, mode: Rounding::HalfUp })?;
        let zero = rounded.digits.is_zero();
        Ok((!zero).then(|| precision(&rounded.digits) - 1 - rounded.scale as i64))
    }

    /// Moves the point to the right, or to the left if negative.
    pub fn shifted(&self, places: i64) -> Result<Decimal> {
        Ok(Decimal { digits: self.digits.clone(), scale: scale_of(self.scale as i64 - places)? })
    }

    /// Rounded to so many places after the point, in digits without a sign.
    pub fn digits_after_rounding(&self, places: usize, mode: Rounding) -> Result<String> {
        let places = places.min(400);
        let text = self.with_scale(places as i32, mode)?.with_point(places);
        Ok(text.trim_start_matches('-').to_string())
    }
}

impl Object for Whole {
    fn class(&self) -> ClassId {
        types::BIG_INTEGER
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.0.to_string())
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Whole>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        hash(&self.0)
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        other.as_obj::<Whole>().map(|other| self.0.cmp(&other.0))
    }
}

fn hash(number: &BigInt) -> i32 {
    let (sign, words) = number.to_u32_digits();
    let hash = words.iter().rev().fold(0i32, |h, word| h.wrapping_mul(31).wrapping_add(*word as i32));
    if sign == Sign::Minus { hash.wrapping_neg() } else { hash }
}

impl Object for Decimal {
    fn class(&self) -> ClassId {
        types::BIG_DECIMAL
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.text(false))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Decimal>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        hash(&self.digits).wrapping_mul(31).wrapping_add(self.scale)
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        other.as_obj::<Decimal>().map(|other| self.compare(other))
    }
}

/// `doubleValue()` of the numbers in this module.
pub(crate) fn to_f64(value: &Value) -> Option<f64> {
    match (value.as_obj::<Whole>(), value.as_obj::<Decimal>()) {
        (Some(Whole(number)), _) => number.to_f64(),
        (_, Some(number)) => Some(number.to_f64()),
        _ => None,
    }
}

/// `longValue()`: the lowest 64 bits.
pub(crate) fn low_bits(value: &Value) -> i64 {
    let low = |number: &BigInt| {
        let (sign, words) = number.to_u64_digits();
        let low = words.first().copied().unwrap_or(0) as i64;
        if sign == Sign::Minus { low.wrapping_neg() } else { low }
    };
    match (value.as_obj::<Whole>(), value.as_obj::<Decimal>()) {
        (Some(Whole(number)), _) => low(number),
        (_, Some(number)) => number.whole().map_or(0, |number| low(&number)),
        _ => value.to_i64(),
    }
}

/// The number the way JSON has it.
pub(crate) fn to_json(value: &Value) -> Option<Box<RawValue>> {
    let text = match (value.as_obj::<Whole>(), value.as_obj::<Decimal>()) {
        (Some(Whole(number)), _) => number.to_string(),
        (_, Some(number)) => number.text(false),
        _ => return None,
    };
    RawValue::from_string(text).ok()
}

/// Any number as a decimal one, for formatting.
pub(crate) fn as_decimal(value: &Value) -> Option<Decimal> {
    match (value.as_obj::<Whole>(), value.as_obj::<Decimal>()) {
        (Some(Whole(number)), _) => Some(Decimal::new(number.clone(), 0)),
        (_, Some(number)) => Some(number.clone()),
        _ => match value {
            Value::Double(v) => Decimal::from_double(*v).ok(),
            Value::Float(v) => Decimal::from_double(*v as f64).ok(),
            _ if value.is_number() => Some(Decimal::new(value.to_i64().into(), 0)),
            _ => None,
        },
    }
}

/// The number a text such as `1.5E-7` stands for.
pub(crate) fn read_shown(text: &str) -> Option<Decimal> {
    Decimal::read(text)
}

pub(crate) fn is_decimal(value: &Value) -> bool {
    value.as_obj::<Decimal>().is_some()
}

/// A value that has to be a `BigInteger`.
pub(crate) fn as_whole(value: &Value) -> Result<&BigInt> {
    match value.as_obj::<Whole>() {
        Some(Whole(number)) => Ok(number),
        None => Err(missing(value, types::BIG_INTEGER)),
    }
}

fn dec(value: &Value) -> Result<&Decimal> {
    value.as_obj::<Decimal>().ok_or_else(|| missing(value, types::BIG_DECIMAL))
}

fn context(value: &Value) -> Result<MathContext> {
    value.as_obj::<MathContext>().copied().ok_or_else(|| missing(value, types::MATH_CONTEXT))
}

pub(crate) fn mode(value: &Value) -> Result<Rounding> {
    value.as_obj::<Rounding>().copied().ok_or_else(|| missing(value, types::ROUNDING_MODE))
}

fn missing(value: &Value, class: ClassId) -> crate::error::Thrown {
    if value.is_null() {
        null_pointer(format!("a value of {} is null", class.name()))
    } else {
        wrong_class(value, ty::class(class))
    }
}

fn read_whole(text: &Value, radix: i32) -> Result {
    let text = text.as_str()?;
    if text.is_empty() {
        return Err(number_format("Zero length BigInteger"));
    }
    if !(2..=36).contains(&radix) {
        return Err(number_format("Radix out of range"));
    }
    if text.len() as i64 > MAX_DIGITS {
        return Err(too_large());
    }
    meter::work(text.len() * text.len() / 4096);
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if digits.is_empty() {
        return Err(number_format("Zero length BigInteger"));
    }
    if digits.contains(['-', '+']) {
        return Err(number_format("Illegal embedded sign character"));
    }
    match BigInt::parse_bytes(text.as_bytes(), radix as u32).filter(|_| !digits.contains('_')) {
        Some(number) => whole(number),
        None => {
            // Java reads up to nine digits at once and names those.
            let group = match digits.len() % 9 {
                0 => &digits.as_bytes()[..9.min(digits.len())],
                first => &digits.as_bytes()[..first],
            };
            Err(number_format(format!("For input string: \"{}\"", String::from_utf8_lossy(group))))
        }
    }
}

pub(super) fn install(b: &mut Builder) {
    install_whole(b);
    install_decimal(b);
    b.class(types::MATH_CONTEXT)
        .create("(int)", |_, a| new_context(&a[0], Rounding::HalfUp))
        .create("(int, RoundingMode)", |_, a| new_context(&a[0], mode(&a[1])?))
        .method("int getPrecision()", |_, a| Ok(Value::Int(context(&a[0])?.precision as i32)))
        .method("RoundingMode getRoundingMode()", |_, a| Ok(Value::obj(context(&a[0])?.mode)))
        .constant("MathContext UNLIMITED", || Value::obj(EXACT))
        .constant("MathContext DECIMAL32", || {
            Value::obj(MathContext { precision: 7, mode: Rounding::HalfEven })
        })
        .constant("MathContext DECIMAL64", || {
            Value::obj(MathContext { precision: 16, mode: Rounding::HalfEven })
        })
        .constant("MathContext DECIMAL128", || {
            Value::obj(MathContext { precision: 34, mode: Rounding::HalfEven })
        });
    b.class(types::ROUNDING_MODE)
        .fixed("RoundingMode valueOf(String)", |_, a| {
            let name = a[0].as_str()?;
            match ROUNDINGS.iter().find(|(_, own)| *own == name) {
                Some((mode, _)) => Ok(Value::obj(*mode)),
                None => Err(illegal_argument(format!("No enum constant java.math.RoundingMode.{name}"))),
            }
        })
        .fixed("RoundingMode[] values()", |_, _| {
            let all = ROUNDINGS.iter().map(|(mode, _)| Value::obj(*mode)).collect();
            Ok(Value::array(ty::class(types::ROUNDING_MODE), all))
        })
        .constant("RoundingMode UP", || Value::obj(Rounding::Up))
        .constant("RoundingMode DOWN", || Value::obj(Rounding::Down))
        .constant("RoundingMode CEILING", || Value::obj(Rounding::Ceiling))
        .constant("RoundingMode FLOOR", || Value::obj(Rounding::Floor))
        .constant("RoundingMode HALF_UP", || Value::obj(Rounding::HalfUp))
        .constant("RoundingMode HALF_DOWN", || Value::obj(Rounding::HalfDown))
        .constant("RoundingMode HALF_EVEN", || Value::obj(Rounding::HalfEven))
        .constant("RoundingMode UNNECESSARY", || Value::obj(Rounding::Unnecessary));
}

fn new_context(precision: &Value, mode: Rounding) -> Result {
    match precision.to_i64() {
        precision @ 0.. => Ok(Value::obj(MathContext { precision, mode })),
        _ => Err(illegal_argument("Digits < 0")),
    }
}

fn by_zero(number: &BigInt) -> Result<()> {
    if number.is_zero() { Err(arithmetic("BigInteger divide by zero")) } else { Ok(()) }
}

fn positive(modulus: &BigInt) -> Result<()> {
    if modulus.is_positive() { Ok(()) } else { Err(arithmetic("BigInteger: modulus not positive")) }
}

fn bit_index(at: &Value) -> Result<u64> {
    match u64::try_from(at.to_i64()) {
        Ok(at) if at <= MAX_BITS => Ok(at),
        Ok(_) => Err(too_large()),
        Err(_) => Err(arithmetic("Negative bit address")),
    }
}

/// Moves the bits up, or down for a negative count.
fn shifted(number: &BigInt, by: i64) -> Result {
    if by > MAX_BITS as i64 && !number.is_zero() {
        return Err(too_large());
    }
    // Halves go towards negative infinity, as they do here.
    whole(if by >= 0 { number << by as u64 } else { number >> by.unsigned_abs() })
}

fn install_whole(b: &mut Builder) {
    b.class(types::BIG_INTEGER)
        .create("(String)", |_, a| read_whole(&a[0], 10))
        .create("(String, int)", |_, a| read_whole(&a[0], a[1].to_i32()))
        .fixed("BigInteger valueOf(long)", |_, a| whole(a[0].to_i64().into()))
        .constant("BigInteger ZERO", || Value::obj(Whole(BigInt::zero())))
        .constant("BigInteger ONE", || Value::obj(Whole(BigInt::one())))
        .constant("BigInteger TEN", || Value::obj(Whole(10.into())))
        .method("BigInteger abs()", |_, a| whole(as_whole(&a[0])?.abs()))
        .method("BigInteger add(BigInteger)", |_, a| whole(as_whole(&a[0])? + as_whole(&a[1])?))
        .method("BigInteger and(BigInteger)", |_, a| whole(as_whole(&a[0])? & as_whole(&a[1])?))
        .method("BigInteger andNot(BigInteger)", |_, a| whole(as_whole(&a[0])? & !as_whole(&a[1])?.clone()))
        .method("int bitCount()", |_, a| {
            // Of the bits that differ from the sign.
            let number = as_whole(&a[0])?;
            let shown = if number.is_negative() { !number.clone() } else { number.clone() };
            Ok(Value::Int(shown.magnitude().count_ones() as i32))
        })
        .method("int bitLength()", |_, a| {
            let number = as_whole(&a[0])?;
            Ok(Value::Int(if number.is_negative() { (!number.clone()).bits() } else { number.bits() } as i32))
        })
        .method("byte byteValueExact()", |_, a| {
            as_whole(&a[0])?
                .to_i8()
                .map(Value::Byte)
                .ok_or_else(|| arithmetic("BigInteger out of byte range"))
        })
        .method("BigInteger clearBit(int)", |_, a| {
            let mut number = as_whole(&a[0])?.clone();
            number.set_bit(bit_index(&a[1])?, false);
            whole(number)
        })
        .method("int compareTo(BigInteger)", |_, a| {
            Ok(Value::Int(as_whole(&a[0])?.cmp(as_whole(&a[1])?) as i32))
        })
        .method("BigInteger divide(BigInteger)", |_, a| {
            by_zero(as_whole(&a[1])?)?;
            whole(as_whole(&a[0])? / as_whole(&a[1])?)
        })
        .method("BigInteger[] divideAndRemainder(BigInteger)", |_, a| {
            let (number, by) = (as_whole(&a[0])?, as_whole(&a[1])?);
            by_zero(by)?;
            Ok(Value::array(ty::class(types::BIG_INTEGER), vec![whole(number / by)?, whole(number % by)?]))
        })
        .method("BigInteger flipBit(int)", |_, a| {
            let (mut number, at) = (as_whole(&a[0])?.clone(), bit_index(&a[1])?);
            number.set_bit(at, !number.bit(at));
            whole(number)
        })
        .method("BigInteger gcd(BigInteger)", |_, a| {
            let (mut x, mut y) = (as_whole(&a[0])?.abs(), as_whole(&a[1])?.abs());
            while !y.is_zero() {
                let rest = &x % &y;
                x = std::mem::replace(&mut y, rest);
                meter::work(1 + x.bits() as usize / 512);
                meter::check(None)?;
            }
            whole(x)
        })
        .method("int getLowestSetBit()", |_, a| {
            Ok(Value::Int(as_whole(&a[0])?.trailing_zeros().map_or(-1, |bit| bit as i32)))
        })
        .method("int intValueExact()", |_, a| {
            as_whole(&a[0])?.to_i32().map(Value::Int).ok_or_else(|| arithmetic("BigInteger out of int range"))
        })
        .method("long longValueExact()", |_, a| {
            as_whole(&a[0])?
                .to_i64()
                .map(Value::Long)
                .ok_or_else(|| arithmetic("BigInteger out of long range"))
        })
        .method("short shortValueExact()", |_, a| {
            as_whole(&a[0])?
                .to_i16()
                .map(Value::Short)
                .ok_or_else(|| arithmetic("BigInteger out of short range"))
        })
        .method("BigInteger max(BigInteger)", |_, a| {
            Ok(if as_whole(&a[0])? > as_whole(&a[1])? { a[0].clone() } else { a[1].clone() })
        })
        .method("BigInteger min(BigInteger)", |_, a| {
            Ok(if as_whole(&a[0])? < as_whole(&a[1])? { a[0].clone() } else { a[1].clone() })
        })
        .method("BigInteger mod(BigInteger)", |_, a| {
            let (number, by) = (as_whole(&a[0])?, as_whole(&a[1])?);
            positive(by)?;
            whole(((number % by) + by) % by)
        })
        .method("BigInteger modInverse(BigInteger)", |_, a| {
            let (number, by) = (as_whole(&a[0])?, as_whole(&a[1])?);
            positive(by)?;
            work_of_powers(by.bits())?;
            whole(number.modinv(by).ok_or_else(|| arithmetic("BigInteger not invertible."))?)
        })
        .method("BigInteger modPow(BigInteger, BigInteger)", |_, a| {
            let (number, power, by) = (as_whole(&a[0])?, as_whole(&a[1])?, as_whole(&a[2])?);
            positive(by)?;
            work_of_powers(by.bits().max(power.bits()))?;
            if power.is_negative() {
                let inverse = number.modinv(by).ok_or_else(|| arithmetic("BigInteger not invertible."))?;
                return whole(inverse.modpow(&power.abs(), by));
            }
            whole((number.modpow(power, by) + by) % by)
        })
        .method("BigInteger multiply(BigInteger)", |_, a| whole(as_whole(&a[0])? * as_whole(&a[1])?))
        .method("BigInteger negate()", |_, a| whole(-as_whole(&a[0])?.clone()))
        .method("BigInteger not()", |_, a| whole(!as_whole(&a[0])?.clone()))
        .method("BigInteger or(BigInteger)", |_, a| whole(as_whole(&a[0])? | as_whole(&a[1])?))
        .method("BigInteger pow(int)", |_, a| {
            let number = as_whole(&a[0])?;
            let Ok(power) = u32::try_from(a[1].to_i32()) else { return Err(arithmetic("Negative exponent")) };
            power_fits(number, power)?;
            whole(number.pow(power))
        })
        .method("BigInteger remainder(BigInteger)", |_, a| {
            by_zero(as_whole(&a[1])?)?;
            whole(as_whole(&a[0])? % as_whole(&a[1])?)
        })
        .method("BigInteger setBit(int)", |_, a| {
            let mut number = as_whole(&a[0])?.clone();
            number.set_bit(bit_index(&a[1])?, true);
            whole(number)
        })
        .method("BigInteger shiftLeft(int)", |_, a| shifted(as_whole(&a[0])?, a[1].to_i64()))
        .method("BigInteger shiftRight(int)", |_, a| shifted(as_whole(&a[0])?, -a[1].to_i64()))
        .method("int signum()", |_, a| Ok(Value::Int(sign(as_whole(&a[0])?))))
        .method("BigInteger subtract(BigInteger)", |_, a| whole(as_whole(&a[0])? - as_whole(&a[1])?))
        .method("boolean testBit(int)", |_, a| Ok(Value::Bool(as_whole(&a[0])?.bit(bit_index(&a[1])?))))
        .method("byte[] toByteArray()", |_, a| {
            let bytes = as_whole(&a[0])?.to_signed_bytes_be();
            Ok(Value::array(ty::BYTE, bytes.into_iter().map(|b| Value::Byte(b as i8)).collect()))
        })
        .method("String toString(int)", |_, a| {
            let radix = Some(a[1].to_i32()).filter(|r| (2..=36).contains(r)).unwrap_or(10);
            Ok(Value::str(as_whole(&a[0])?.to_str_radix(radix as u32)))
        })
        .method("BigInteger xor(BigInteger)", |_, a| whole(as_whole(&a[0])? ^ as_whole(&a[1])?));
}

fn sign(number: &BigInt) -> i32 {
    number.sign().cmp(&Sign::NoSign) as i32
}

/// Numbers to a power modulo another take time with the cube of their size.
fn work_of_powers(bits: u64) -> Result<()> {
    let words = bits as usize / 64 + 1;
    meter::work(words * words * words / 4);
    if words > 128 {
        return Err(too_large());
    }
    meter::check(None)
}

fn power_fits(number: &BigInt, power: u32) -> Result<()> {
    let small = number.magnitude().bits() <= 1;
    if !small && (number.bits() - 1).saturating_mul(power as u64) > MAX_BITS {
        Err(too_large())
    } else {
        Ok(())
    }
}

/// Runs an operation on two decimals, and rounds if there is a context.
fn two(a: &[Value], run: fn(&Decimal, &Decimal) -> Result<Decimal>) -> Result {
    let result = run(dec(&a[0])?, dec(&a[1])?)?;
    match a.get(2) {
        Some(to) => decimal(result.rounded(context(to)?)?),
        None => decimal(result),
    }
}

fn add(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    two(a, Decimal::plus)
}

fn subtract(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    two(a, |x, y| x.plus(&y.negated()))
}

fn multiply(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    two(a, Decimal::times)
}

fn whole_quotient(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    two(a, Decimal::divided_whole)
}

fn remainder(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    two(a, Decimal::rest)
}

fn both(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    let parts = vec![two(a, Decimal::divided_whole)?, two(a, Decimal::rest)?];
    Ok(Value::array(ty::class(types::BIG_DECIMAL), parts))
}

fn power(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    let (number, power) = (dec(&a[0])?, a[1].to_i32());
    if !(0..=999_999_999).contains(&power) {
        return Err(arithmetic("Invalid operation"));
    }
    power_fits(&number.digits, power as u32)?;
    let scale = scale_of(number.scale as i64 * power as i64)?;
    let result = Decimal::new(number.digits.pow(power as u32), scale);
    decimal(match a.get(2) {
        Some(to) => result.rounded(context(to)?)?,
        None => result,
    })
}

fn moved(number: &Decimal, left: i64) -> Result {
    let scale = scale_of(number.scale as i64 + left)?;
    let moved = Decimal::new(number.digits.clone(), scale);
    decimal(if scale < 0 { moved.with_scale(0, Rounding::Unnecessary)? } else { moved })
}

/// A whole number of a smaller kind, or an error if it does not fit.
fn fitting(number: &Value, low: i64, high: i64, make: fn(i64) -> Value) -> Result {
    let whole = dec(number)?.exact()?;
    match whole.to_i64().filter(|v| (low..=high).contains(v)) {
        Some(value) => Ok(make(value)),
        None => Err(arithmetic("Overflow")),
    }
}

fn install_decimal(b: &mut Builder) {
    b.class(types::BIG_DECIMAL)
        .create("(String)", |_, a| read_decimal(&a[0]).and_then(decimal))
        .create("(String, MathContext)", |_, a| decimal(read_decimal(&a[0])?.rounded(context(&a[1])?)?))
        .fixed("BigDecimal valueOf(double)", |_, a| decimal(Decimal::from_double(a[0].to_f64())?))
        .constant("BigDecimal ZERO", || Value::obj(Decimal::new(BigInt::zero(), 0)))
        .constant("BigDecimal ONE", || Value::obj(Decimal::new(BigInt::one(), 0)))
        .constant("BigDecimal TEN", || Value::obj(Decimal::new(10.into(), 0)))
        .method("BigDecimal abs()", |_, a| absolute(&a[0], EXACT))
        .method("BigDecimal abs(MathContext)", |_, a| absolute(&a[0], context(&a[1])?))
        .method("BigDecimal add(BigDecimal)", add)
        .method("BigDecimal add(BigDecimal, MathContext)", add)
        .method("byte byteValueExact()", |_, a| {
            fitting(&a[0], i8::MIN as i64, i8::MAX as i64, |v| Value::Byte(v as i8))
        })
        .method("int compareTo(BigDecimal)", |_, a| Ok(Value::Int(dec(&a[0])?.compare(dec(&a[1])?) as i32)))
        .method("BigDecimal divide(BigDecimal)", |_, a| decimal(dec(&a[0])?.divided(dec(&a[1])?, EXACT)?))
        .method("BigDecimal divide(BigDecimal, MathContext)", |_, a| {
            decimal(dec(&a[0])?.divided(dec(&a[1])?, context(&a[2])?)?)
        })
        .method("BigDecimal[] divideAndRemainder(BigDecimal)", both)
        .method("BigDecimal[] divideAndRemainder(BigDecimal, MathContext)", both)
        .method("BigDecimal divideToIntegralValue(BigDecimal)", whole_quotient)
        .method("BigDecimal divideToIntegralValue(BigDecimal, MathContext)", whole_quotient)
        .method("int intValueExact()", |_, a| {
            fitting(&a[0], i32::MIN as i64, i32::MAX as i64, |v| Value::Int(v as i32))
        })
        .method("long longValueExact()", |_, a| fitting(&a[0], i64::MIN, i64::MAX, Value::Long))
        .method("short shortValueExact()", |_, a| {
            fitting(&a[0], i16::MIN as i64, i16::MAX as i64, |v| Value::Short(v as i16))
        })
        .method("BigDecimal max(BigDecimal)", |_, a| {
            Ok(if dec(&a[0])?.compare(dec(&a[1])?).is_ge() { a[0].clone() } else { a[1].clone() })
        })
        .method("BigDecimal min(BigDecimal)", |_, a| {
            Ok(if dec(&a[0])?.compare(dec(&a[1])?).is_le() { a[0].clone() } else { a[1].clone() })
        })
        .method("BigDecimal movePointLeft(int)", |_, a| moved(dec(&a[0])?, a[1].to_i64()))
        .method("BigDecimal movePointRight(int)", |_, a| moved(dec(&a[0])?, -a[1].to_i64()))
        .method("BigDecimal multiply(BigDecimal)", multiply)
        .method("BigDecimal multiply(BigDecimal, MathContext)", multiply)
        .method("BigDecimal negate()", |_, a| decimal(dec(&a[0])?.negated()))
        .method("BigDecimal negate(MathContext)", |_, a| {
            decimal(dec(&a[0])?.negated().rounded(context(&a[1])?)?)
        })
        .method("BigDecimal plus()", |_, a| Ok(a[0].clone()))
        .method("BigDecimal plus(MathContext)", |_, a| decimal(dec(&a[0])?.clone().rounded(context(&a[1])?)?))
        .method("BigDecimal pow(int)", power)
        .method("BigDecimal pow(int, MathContext)", power)
        .method("int precision()", |_, a| Ok(Value::Int(precision(&dec(&a[0])?.digits) as i32)))
        .method("BigDecimal remainder(BigDecimal)", remainder)
        .method("BigDecimal remainder(BigDecimal, MathContext)", remainder)
        .method("BigDecimal round(MathContext)", |_, a| {
            decimal(dec(&a[0])?.clone().rounded(context(&a[1])?)?)
        })
        .method("int scale()", |_, a| Ok(Value::Int(dec(&a[0])?.scale)))
        .method("BigDecimal scaleByPowerOfTen(int)", |_, a| {
            let number = dec(&a[0])?;
            let scale = scale_of(number.scale as i64 - a[1].to_i64())?;
            decimal(Decimal::new(number.digits.clone(), scale))
        })
        .method("BigDecimal setScale(int)", |_, a| {
            decimal(dec(&a[0])?.with_scale(a[1].to_i32(), Rounding::Unnecessary)?)
        })
        .method("BigDecimal setScale(int, RoundingMode)", |_, a| {
            decimal(dec(&a[0])?.with_scale(a[1].to_i32(), mode(&a[2])?)?)
        })
        .method("int signum()", |_, a| Ok(Value::Int(sign(&dec(&a[0])?.digits))))
        .method("BigDecimal stripTrailingZeros()", |_, a| {
            let number = dec(&a[0])?;
            if number.digits.is_zero() {
                return decimal(Decimal::new(BigInt::zero(), 0));
            }
            decimal(number.clone().stripped(i32::MIN as i64))
        })
        .method("BigDecimal subtract(BigDecimal)", subtract)
        .method("BigDecimal subtract(BigDecimal, MathContext)", subtract)
        .method("BigInteger toBigInteger()", |_, a| whole(dec(&a[0])?.whole()?))
        .method("BigInteger toBigIntegerExact()", |_, a| whole(dec(&a[0])?.exact()?))
        .method("String toEngineeringString()", |_, a| Ok(Value::str(dec(&a[0])?.text(true))))
        .method("String toPlainString()", |_, a| Ok(Value::str(dec(&a[0])?.plain()?)))
        .method("BigDecimal ulp()", |_, a| decimal(Decimal::new(BigInt::one(), dec(&a[0])?.scale)));
}

fn absolute(value: &Value, to: MathContext) -> Result {
    let number = dec(value)?;
    decimal(Decimal::new(number.digits.abs(), number.scale).rounded(to)?)
}

fn read_decimal(text: &Value) -> Result<Decimal> {
    let text = text.as_str()?;
    if let Some(number) = Decimal::read(text) {
        return Ok(number);
    }
    if text.is_empty() {
        let cause = crate::error::array_index("Index 0 out of bounds for length 0");
        return Err(crate::error::throw_bare(types::NUMBER_FORMAT).because(&cause));
    }
    let wrong = text.chars().find(|c| !c.is_ascii_digit() && !"+-.eE".contains(*c));
    Err(match wrong {
        Some(c) => number_format(format!(
            "Character {c} is neither a decimal digit number, decimal point, nor \"e\" notation exponential mark."
        )),
        None if text.len() as i64 > MAX_DIGITS => too_large(),
        None => crate::error::throw_bare(types::NUMBER_FORMAT),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::read(text).unwrap()
    }

    #[test]
    fn decimals_print_as_in_java() {
        for text in ["0", "0.00", "-1.50", "1E+3", "1.234E+7", "1E-7", "0.000001", "123.456"] {
            assert_eq!(d(text).text(false), text);
        }
        assert_eq!(d("1.2E+10").text(true), "12E+9");
        assert_eq!(d("0.00001234E-5").text(true), "123.4E-12");
    }

    #[test]
    fn division_keeps_the_preferred_scale() {
        assert_eq!(d("10").divided(&d("4"), EXACT).unwrap().text(false), "2.5");
        assert_eq!(d("1.00").divided(&d("2"), EXACT).unwrap().text(false), "0.50");
        assert_eq!(d("100").divided(&d("1.0"), EXACT).unwrap().text(false), "1.0E+2");
        assert!(d("1").divided(&d("3"), EXACT).is_err());
        let five = MathContext { precision: 5, mode: Rounding::HalfUp };
        assert_eq!(d("2").divided(&d("3"), five).unwrap().text(false), "0.66667");
        assert_eq!(d("10").divided(&d("3"), five).unwrap().text(false), "3.3333");
    }

    #[test]
    fn numbers_far_apart_compare() {
        assert_eq!(d("1E+2000000000").compare(&d("1")), Ordering::Greater);
        assert_eq!(d("-1E+2000000000").compare(&d("-1")), Ordering::Less);
        assert_eq!(d("1.0").compare(&d("1.00")), Ordering::Equal);
        assert!(d("1E+2000000000").plus(&d("1")).is_err());
    }
}
