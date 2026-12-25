//! `java.util.Random`, with the numbers Java gives for the same seed.

use std::cell::Cell;
use std::hash::{BuildHasher, Hasher, RandomState};

use super::Builder;
use super::stream::numbers;
use crate::error::{Result, illegal_argument};
use crate::meter;
use crate::ops::wrong_class;
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Value};

pub(crate) struct Random {
    seed: Cell<u64>,
    /// Gaussians come in pairs; the second one waits here.
    gaussian: Cell<Option<f64>>,
}

const MULTIPLIER: u64 = 0x5_DEEC_E66D;
const MASK: u64 = (1 << 48) - 1;

impl Object for Random {
    fn class(&self) -> ClassId {
        types::RANDOM
    }
}

impl Random {
    pub fn seeded(seed: i64) -> Random {
        Random { seed: Cell::new((seed as u64 ^ MULTIPLIER) & MASK), gaussian: Cell::new(None) }
    }

    /// One nobody can foretell.
    pub fn fresh() -> Random {
        Random::seeded(any_bits() as i64)
    }

    fn next(&self, bits: u32) -> i32 {
        let seed = self.seed.get().wrapping_mul(MULTIPLIER).wrapping_add(0xB) & MASK;
        self.seed.set(seed);
        (seed >> (48 - bits)) as u32 as i32
    }

    /// A number from zero up to a positive bound.
    pub fn below(&self, bound: i32) -> i32 {
        let bits = self.next(31);
        if bound & (bound - 1) == 0 {
            return ((bound as i64 * bits as i64) >> 31) as i32;
        }
        let mut bits = bits;
        // Numbers of the last, incomplete round would come up more often.
        loop {
            let value = bits % bound;
            if bits.wrapping_sub(value).wrapping_add(bound - 1) >= 0 {
                return value;
            }
            bits = self.next(31);
        }
    }

    fn long(&self) -> i64 {
        ((self.next(32) as i64) << 32).wrapping_add(self.next(32) as i64)
    }

    fn double(&self) -> f64 {
        (((self.next(26) as i64) << 27) + self.next(27) as i64) as f64 / (1u64 << 53) as f64
    }

    fn gaussian(&self) -> f64 {
        if let Some(value) = self.gaussian.take() {
            return value;
        }
        loop {
            let (x, y) = (2.0 * self.double() - 1.0, 2.0 * self.double() - 1.0);
            let size = x * x + y * y;
            if size < 1.0 && size != 0.0 {
                let factor = (-2.0 * size.ln() / size).sqrt();
                self.gaussian.set(Some(y * factor));
                return x * factor;
            }
        }
    }

    fn between(&self, low: i32, high: i32) -> i32 {
        let span = high.wrapping_sub(low);
        if span > 0 {
            return self.below(span) + low;
        }
        loop {
            let value = self.next(32);
            if (low..high).contains(&value) {
                return value;
            }
        }
    }

    fn long_between(&self, low: i64, high: i64) -> i64 {
        let value = self.long();
        let span = high.wrapping_sub(low);
        let most = span.wrapping_sub(1);
        if span & most == 0 {
            return (value & most).wrapping_add(low);
        }
        if span > 0 {
            let mut bits = (value as u64 >> 1) as i64;
            loop {
                let value = bits % span;
                if bits.wrapping_add(most).wrapping_sub(value) >= 0 {
                    return value + low;
                }
                bits = (self.long() as u64 >> 1) as i64;
            }
        }
        let mut value = value;
        while !(low..high).contains(&value) {
            value = self.long();
        }
        value
    }
}

/// Bits from the system's source of randomness, by way of the hasher that the
/// standard library seeds from it.
pub(crate) fn any_bits() -> u64 {
    RandomState::new().build_hasher().finish()
}

/// A number from 0 to 1.
pub(crate) fn any() -> f64 {
    (any_bits() >> 11) as f64 / (1u64 << 53) as f64
}

/// Draws a number below a bound from a value that has to be a `Random`.
pub(crate) fn draw(from: &Value, bound: i32) -> Result<i32> {
    own(from).map(|random| random.below(bound))
}

fn own(value: &Value) -> Result<&Random> {
    value.as_obj::<Random>().ok_or_else(|| wrong_class(value, ty::class(types::RANDOM)))
}

/// A stream of so many numbers.
fn many(a: &[Value], class: ClassId, next: impl Fn(&Random) -> Value) -> Result {
    let Ok(count) = usize::try_from(a[1].to_i64()) else {
        return Err(illegal_argument("size must be non-negative"));
    };
    meter::reserve(count.saturating_mul(size_of::<Value>()))?;
    meter::work(count);
    let random = own(&a[0])?;
    Ok(numbers(class, (0..count).map(|_| next(random)).collect()))
}

fn in_order(ordered: bool) -> Result<()> {
    if ordered { Ok(()) } else { Err(illegal_argument("bound must be greater than origin")) }
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::RANDOM)
        .create("()", |_, _| Ok(Value::obj(Random::fresh())))
        .create("(long)", |_, a| Ok(Value::obj(Random::seeded(a[0].to_i64()))))
        .method("DoubleStream doubles(long)", |_, a| {
            many(a, types::DOUBLE_STREAM, |random| Value::Double(random.double()))
        })
        .method("DoubleStream doubles(long, double, double)", |_, a| {
            let (low, high) = (a[2].to_f64(), a[3].to_f64());
            in_order(low < high)?;
            many(a, types::DOUBLE_STREAM, |random| {
                let value = random.double() * (high - low) + low;
                Value::Double(if value >= high { high.next_down() } else { value })
            })
        })
        .method("IntStream ints(long)", |_, a| {
            many(a, types::INT_STREAM, |random| Value::Int(random.next(32)))
        })
        .method("IntStream ints(long, int, int)", |_, a| {
            let (low, high) = (a[2].to_i32(), a[3].to_i32());
            in_order(low < high)?;
            many(a, types::INT_STREAM, |random| Value::Int(random.between(low, high)))
        })
        .method("LongStream longs(long)", |_, a| {
            many(a, types::LONG_STREAM, |random| Value::Long(random.long()))
        })
        .method("LongStream longs(long, long, long)", |_, a| {
            let (low, high) = (a[2].to_i64(), a[3].to_i64());
            in_order(low < high)?;
            many(a, types::LONG_STREAM, |random| Value::Long(random.long_between(low, high)))
        })
        .method("boolean nextBoolean()", |_, a| Ok(Value::Bool(own(&a[0])?.next(1) != 0)))
        .method("void nextBytes(byte[])", |_, a| {
            let (random, into) = (own(&a[0])?, super::string::array(&a[1])?);
            into.edit(|items| {
                for four in items.chunks_mut(4) {
                    let bits = random.next(32);
                    four.iter_mut()
                        .zip(bits.to_le_bytes())
                        .for_each(|(slot, b)| *slot = Value::Byte(b as i8));
                }
            });
            Ok(Value::Null)
        })
        .method("double nextDouble()", |_, a| Ok(Value::Double(own(&a[0])?.double())))
        .method("float nextFloat()", |_, a| Ok(Value::Float(own(&a[0])?.next(24) as f32 / (1 << 24) as f32)))
        .method("double nextGaussian()", |_, a| Ok(Value::Double(own(&a[0])?.gaussian())))
        .method("int nextInt()", |_, a| Ok(Value::Int(own(&a[0])?.next(32))))
        .method("int nextInt(int)", |_, a| match a[1].to_i32() {
            bound @ 1.. => Ok(Value::Int(own(&a[0])?.below(bound))),
            _ => Err(illegal_argument("bound must be positive")),
        })
        .method("long nextLong()", |_, a| Ok(Value::Long(own(&a[0])?.long())))
        .method("void setSeed(long)", |_, a| {
            let (random, fresh) = (own(&a[0])?, Random::seeded(a[1].to_i64()));
            random.seed.set(fresh.seed.get());
            random.gaussian.set(None);
            Ok(Value::Null)
        });
}
