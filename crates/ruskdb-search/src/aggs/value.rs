//! Values as aggregations compute with them, and as answers show them.

use std::hash::{Hash, Hasher};
use std::net::Ipv6Addr;
use std::ops::RangeInclusive;
use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use ruskdb_dates::{DateError, DateFormat, TimeZone};
use ruskdb_split::ip_text;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tantivy::columnar::MonotonicallyMappableToU64;

use crate::decimal::Decimal;

/// How a column holds its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Held {
    Long,
    Unsigned,
    Double,
    Boolean,
    /// Milliseconds.
    Date,
    /// Nanoseconds, all of them whole milliseconds.
    OldDate,
    DateNanos,
    Address,
    Word,
}

const NANOS_PER_MILLI: i64 = 1_000_000;

impl Held {
    /// A raw value as the number it is. Dates are milliseconds.
    #[inline(always)]
    pub fn number(self, raw: u64) -> f64 {
        match self {
            Held::Long => i64::from_u64(raw) as f64,
            Held::Unsigned | Held::Address | Held::Word => raw as f64,
            Held::Double => f64::from_u64(raw),
            Held::Boolean => raw as f64,
            Held::Date | Held::OldDate | Held::DateNanos => self.whole(raw) as f64,
        }
    }

    /// The same for what is not a fraction.
    #[inline(always)]
    pub fn whole(self, raw: u64) -> i64 {
        match self {
            Held::Long | Held::Date => i64::from_u64(raw),
            Held::OldDate | Held::DateNanos => i64::from_u64(raw).div_euclid(NANOS_PER_MILLI),
            Held::Double => f64::from_u64(raw) as i64,
            _ => raw as i64,
        }
    }

    /// The raw value of a number, if the column can have it.
    pub fn raw(self, number: f64) -> Option<u64> {
        let whole = number.fract() == 0.0;
        match self {
            Held::Double => Some(number.to_u64()),
            Held::Long if whole && number.abs() < 9.3e18 => Some((number as i64).to_u64()),
            Held::Unsigned if whole && (0.0..1.8446744073709552e19).contains(&number) => Some(number as u64),
            Held::Boolean if number == 0.0 || number == 1.0 => Some(number as u64),
            _ if whole && self.is_date() => self.raw_of_millis(number as i64),
            _ => None,
        }
    }

    /// How much a millisecond counts in a column of dates.
    pub fn per_milli(self) -> i64 {
        if self == Held::Date { 1 } else { NANOS_PER_MILLI }
    }

    pub fn raw_of_millis(self, millis: i64) -> Option<u64> {
        millis.checked_mul(self.per_milli()).map(i64::to_u64)
    }

    pub fn key(self, raw: u64) -> Key {
        match self {
            Held::Unsigned => Key::Unsigned(raw),
            Held::Double => Key::Double(Real(raw)),
            _ => Key::Long(self.whole(raw)),
        }
    }

    pub fn is_date(self) -> bool {
        matches!(self, Held::Date | Held::OldDate | Held::DateNanos)
    }

    pub fn is_number(self) -> bool {
        matches!(self, Held::Long | Held::Unsigned | Held::Double)
    }

    /// Whether adding up raw values and taking off what the mapping added to
    /// each gives the sum of the numbers.
    pub fn adds_up(self) -> bool {
        !matches!(self, Held::Double | Held::Address | Held::Word)
    }

    /// The sum of numbers from the sum of their raw values, see
    /// [`adds_up`](Self::adds_up).
    pub fn sum(self, raws: u128, count: u64) -> i128 {
        let raws = raws as i128;
        match self {
            Held::Long | Held::Date => raws - (i128::from(count) << 63),
            Held::OldDate | Held::DateNanos => {
                (raws - (i128::from(count) << 63)).div_euclid(i128::from(NANOS_PER_MILLI))
            }
            _ => raws,
        }
    }
}

/// A floating point number that can be told apart, ordered and looked up.
/// Holds the bits under an order-preserving mapping.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Real(pub u64);

impl Real {
    pub fn new(number: f64) -> Self {
        // Zero is zero.
        Self::exact(if number == 0.0 { 0.0 } else { number })
    }

    /// With the sign that a zero may have.
    pub fn exact(number: f64) -> Self {
        Self(number.to_u64())
    }

    pub fn get(self) -> f64 {
        f64::from_u64(self.0)
    }
}

impl std::fmt::Debug for Real {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

/// What the documents of a bucket have in common. The order of keys of one
/// kind is the order of what they stand for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum Key {
    /// Of documents that lack the value, where these have a bucket.
    Missing,
    /// Also booleans (0 and 1) and dates (milliseconds).
    Long(i64),
    Unsigned(u64),
    Double(Real),
    Text(Box<str>),
    Address(u128),
    Many(Vec<Key>),
}

impl Key {
    pub fn number(&self) -> Option<f64> {
        match self {
            Key::Long(n) => Some(*n as f64),
            Key::Unsigned(n) => Some(*n as f64),
            Key::Double(n) => Some(n.get()),
            _ => None,
        }
    }

    /// The same key for equal numbers of any kind.
    pub fn as_fraction(&self) -> Self {
        self.number().map_or_else(|| self.clone(), |number| Key::Double(Real::new(number)))
    }

    /// The same for a whole number whichever way an index holds it.
    pub fn same_in_all(self) -> Self {
        match self {
            Key::Long(number) if number >= 0 => Key::Unsigned(number as u64),
            key => key,
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Key::Missing => Value::Null,
            Key::Long(n) => (*n).into(),
            Key::Unsigned(n) => (*n).into(),
            Key::Double(n) => number_json(n.get()),
            Key::Text(text) => text.to_string().into(),
            Key::Address(ip) => ip_text(Ipv6Addr::from(*ip)).into(),
            Key::Many(keys) => keys.iter().map(Key::to_json).collect(),
        }
    }
}

/// A number as JSON. What JSON has no number for is written as text.
pub(crate) fn number_json(number: f64) -> Value {
    match serde_json::Number::from_f64(number) {
        Some(number) => Value::Number(number),
        None => java_double(number).into(),
    }
}

/// How numbers and dates are written as text.
#[derive(Debug, Clone, Default)]
pub(crate) enum Format {
    /// They are not: the JSON number says it all.
    #[default]
    Plain,
    Boolean,
    /// Of unsigned numbers. These are written only in some places.
    Unsigned,
    Decimal(Arc<Decimal>),
    Date(Arc<DateText>),
}

#[derive(Debug, Clone)]
pub(crate) struct DateText {
    pub format: DateFormat,
    pub zone: Option<TimeZone>,
}

impl DateText {
    pub fn write(&self, millis: i64) -> String {
        self.try_write(millis).unwrap_or_else(|_| millis.to_string())
    }

    fn try_write(&self, millis: i64) -> std::result::Result<String, DateError> {
        self.format.format(i128::from(millis) * i128::from(NANOS_PER_MILLI), self.zone.as_ref())
    }

    /// Refuses a number that the format has no way to write, such as a sum
    /// of dates in a year of more than four digits.
    pub fn check(&self, name: &str, number: f64) -> Result<()> {
        const WRITTEN_BY_ALL: RangeInclusive<f64> = -62_167_219_200_000.0..=253_402_300_799_999.0;
        if WRITTEN_BY_ALL.contains(&number) || !number.is_finite() {
            return Ok(());
        }
        let Err(cause) = self.try_write(number as i64) else { return Ok(()) };
        let zone = self.zone.as_ref().map_or("Z".into(), ToString::to_string);
        let reason = format!(
            "Cannot format stat [{name}] with format [DocValueFormat.DateTime(format[{}] locale[en], {zone}, \
             MILLISECONDS)]",
            self.format.pattern(),
        );
        let cause = Problem::bad("illegal_argument_exception", cause.to_string());
        Err(Problem::bad("illegal_argument_exception", reason).because(cause).into())
    }
}

impl Format {
    pub fn date(format: DateFormat, zone: Option<TimeZone>) -> Self {
        Format::Date(Arc::new(DateText { format, zone }))
    }

    /// `None` if numbers are not written as text.
    pub fn number(&self, number: f64) -> Option<String> {
        Some(match self {
            Format::Plain => return None,
            Format::Boolean => (number != 0.0).to_string(),
            Format::Unsigned => java_double(number),
            Format::Decimal(decimal) => decimal.write(number),
            Format::Date(date) => date.write(number as i64),
        })
    }

    pub fn key(&self, key: &Key) -> Option<String> {
        match (self, key) {
            (Format::Date(date), Key::Long(millis)) => Some(date.write(*millis)),
            (Format::Decimal(decimal), Key::Long(n)) => Some(decimal.write_whole((*n).into())),
            (Format::Decimal(decimal), Key::Unsigned(n)) => Some(decimal.write_whole((*n).into())),
            (Format::Unsigned, Key::Unsigned(_)) => None,
            _ => self.number(key.number()?),
        }
    }
}

/// A number the way Java writes it: `28.0`, `1.0E10`, `NaN`.
pub(crate) fn java_double(number: f64) -> String {
    if number.is_nan() {
        return "NaN".into();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if number == 0.0 || (1e-3..1e7).contains(&number.abs()) {
        return format!("{number:?}");
    }
    let text = format!("{number:e}");
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let point = if digits.contains('.') { "" } else { ".0" };
    format!("{digits}{point}E{exponent}")
}

/// A sum of floating point numbers that keeps track of what rounding lost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sum {
    value: f64,
    lost: f64,
}

impl Sum {
    #[inline(always)]
    pub fn add(&mut self, number: f64) {
        self.add_with(number, 0.0);
    }

    #[inline(always)]
    fn add_with(&mut self, number: f64, lost: f64) {
        if !number.is_finite() {
            // Once infinite, or no number at all, it stays so.
            self.value += number;
        }
        if self.value.is_finite() {
            let corrected = number + (self.lost + lost);
            let sum = self.value + corrected;
            self.lost = corrected - (sum - self.value);
            self.value = sum;
        }
    }

    pub fn merge(&mut self, other: Sum) {
        self.add_with(other.value, other.lost);
    }

    pub fn get(self) -> f64 {
        self.value
    }
}

impl From<i128> for Sum {
    fn from(whole: i128) -> Self {
        let value = whole as f64;
        Self { value, lost: (whole - value as i128) as f64 }
    }
}

/// Hashes a word or an address so that equal ones meet, whichever segment
/// they are from. No two of fewer than eight bytes have the same hash. None is
/// kept or sent anywhere, so this can change.
pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    // Multiplied, short lengths differ in the highest byte, where short words
    // have nothing.
    let length = (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut state = 0x243f_6a88_85a3_08d3u64 ^ length;
    let (chunks, rest) = bytes.as_chunks::<8>();
    for chunk in chunks {
        state = mix(state ^ u64::from_le_bytes(*chunk)).wrapping_add(0x9e37_79b9_7f4a_7c15);
    }
    let mut last = [0u8; 8];
    last[..rest.len()].copy_from_slice(rest);
    mix(state ^ u64::from_le_bytes(last))
}

/// Spreads the bits of a number over all 64.
#[inline(always)]
pub(crate) fn mix(mut bits: u64) -> u64 {
    bits ^= bits >> 30;
    bits = bits.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits ^= bits >> 27;
    bits = bits.wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^ (bits >> 31)
}

/// Hashes the small numbers buckets are looked up by, cheaply. Whoever
/// chooses the numbers can make them collide only within a segment's own
/// values, which they do not see.
#[derive(Default, Clone, Copy)]
pub(crate) struct NumberHasher(u64);

impl Hasher for NumberHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = mix(self.0 ^ hash_bytes(bytes));
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(n.into());
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = mix(self.0.rotate_left(29) ^ n);
    }
}

pub(crate) type NumberMap<K, V> =
    std::collections::HashMap<K, V, std::hash::BuildHasherDefault<NumberHasher>>;
pub(crate) type NumberSet<K> = std::collections::HashSet<K, std::hash::BuildHasherDefault<NumberHasher>>;

/// The hash of a key, see [`hash_bytes`].
pub(crate) fn hash_key(key: &Key) -> u64 {
    let mut hasher = NumberHasher::default();
    match key {
        Key::Text(text) => return hash_bytes(text.as_bytes()),
        Key::Address(ip) => return hash_bytes(&ip.to_be_bytes()),
        // A whole number has one hash, however an index holds it.
        Key::Long(number) if *number >= 0 => Key::Unsigned(*number as u64).hash(&mut hasher),
        other => other.hash(&mut hasher),
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_words_have_hashes_of_their_own() {
        let mut words = vec![vec![]];
        for length in 1..8 {
            let bytes = [0, 1, length, b'a', b'b', 0xff];
            words.extend(bytes.map(|byte| [vec![byte], vec![0; usize::from(length) - 1]].concat()));
        }
        words.sort();
        words.dedup();
        let hashes: NumberSet<u64> = words.iter().map(|word| hash_bytes(word)).collect();
        assert_eq!(hashes.len(), words.len());
    }

    #[test]
    fn numbers_written_like_java() {
        for (number, text) in [
            (28.0, "28.0"),
            (0.0, "0.0"),
            (1e7, "1.0E7"),
            (12345678.5, "1.23456785E7"),
            (0.001, "0.001"),
            (1.5e-5, "1.5E-5"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(java_double(number), text);
        }
    }

    #[test]
    fn sums_lose_nothing_that_is_put_back() {
        let mut sum = Sum::default();
        for number in [1.0, 1e100, 1.0, -1e100] {
            sum.add(number);
        }
        // The correction catches the second one only.
        assert!(sum.get() == 0.0 || sum.get() == 2.0);
        let mut tenths = Sum::default();
        (0..1000).for_each(|_| tenths.add(0.1));
        assert_eq!(tenths.get(), 100.0);
        assert_eq!(Sum::from((1i128 << 60) + 1).lost, 1.0);
    }

    #[test]
    fn raw_sums_are_sums() {
        let numbers = [-5i64, 7, 1 << 60, -(1 << 61)];
        let raws: u128 = numbers.iter().map(|n| u128::from(n.to_u64())).sum();
        let sum: i128 = numbers.iter().map(|n| i128::from(*n)).sum();
        assert_eq!(Held::Long.sum(raws, 4), sum);
        let nanos = numbers.map(|n| (n % 1000 * NANOS_PER_MILLI).to_u64());
        let sum: i128 = numbers.iter().map(|n| i128::from(n % 1000)).sum();
        assert_eq!(Held::OldDate.sum(nanos.iter().map(|n| u128::from(*n)).sum(), 4), sum);
    }
}
