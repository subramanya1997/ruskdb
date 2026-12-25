//! The loops that vectors are compared in.
//!
//! They are written so that the compiler turns them into vector instructions:
//! a fixed number of sums runs side by side, which also makes the order of
//! the additions, and with it the last digit of a result, the same on every
//! machine. For x86-64 each loop is compiled a second time for AVX2, which
//! not every such machine has; the instructions all others of its kind and
//! all 64-bit ARM machines have are used without asking.

/// Sums that run side by side.
const LANES: usize = 32;

/// Defines a function that runs the best copy of its body.
macro_rules! dispatched {
    ($(#[$doc:meta])* $visible:vis fn $name:ident($($arg:ident: $type:ty),*) -> $result:ty $body:block) => {
        $(#[$doc])*
        #[inline]
        #[allow(unsafe_code)]
        $visible fn $name($($arg: $type),*) -> $result {
            #[inline(always)]
            fn portable($($arg: $type),*) -> $result $body

            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2,popcnt")]
                fn wide($($arg: $type),*) -> $result {
                    portable($($arg),*)
                }
                if std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("popcnt")
                {
                    // SAFETY: the machine has just been asked for the
                    // features the function is compiled with.
                    return unsafe { wide($($arg),*) };
                }
            }
            portable($($arg),*)
        }
    };
}

/// Adds up `term` of each pair of numbers.
#[inline(always)]
fn sum<const SIZE: usize>(
    query: &[f32],
    stored: &[u8],
    read: impl Fn([u8; SIZE]) -> f32,
    term: impl Fn(f32, f32) -> f32,
) -> f32 {
    let mut sums = [0.0f32; LANES];
    let mut queries = query.chunks_exact(LANES);
    let mut storeds = stored.chunks_exact(LANES * SIZE);
    let number = |bytes: &[u8], at: usize| {
        let mut own = [0; SIZE];
        own.copy_from_slice(&bytes[at * SIZE..(at + 1) * SIZE]);
        read(own)
    };
    for (query, stored) in (&mut queries).zip(&mut storeds) {
        for lane in 0..LANES {
            sums[lane] += term(query[lane], number(stored, lane));
        }
    }
    let rest = storeds.remainder();
    for (lane, query) in queries.remainder().iter().enumerate().take(rest.len() / SIZE) {
        sums[lane] += term(*query, number(rest, lane));
    }
    together(sums)
}

#[inline(always)]
fn together(mut sums: [f32; LANES]) -> f32 {
    let mut width = LANES;
    while width > 1 {
        width /= 2;
        for lane in 0..width {
            sums[lane] += sums[lane + width];
        }
    }
    sums[0]
}

#[inline(always)]
fn wide_float(bytes: [u8; 4]) -> f32 {
    f32::from_le_bytes(bytes)
}

#[inline(always)]
fn narrow_float(bytes: [u8; 2]) -> f32 {
    f32::from_bits(u32::from(u16::from_le_bytes(bytes)) << 16)
}

#[inline(always)]
fn product(a: f32, b: f32) -> f32 {
    a * b
}

#[inline(always)]
fn square(a: f32, b: f32) -> f32 {
    (a - b) * (a - b)
}

/// The same for numbers that are all in memory.
#[inline(always)]
fn sum_plain(a: &[f32], b: &[f32], term: impl Fn(f32, f32) -> f32) -> f32 {
    let mut sums = [0.0f32; LANES];
    let (mut left, mut right) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    for (a, b) in (&mut left).zip(&mut right) {
        for lane in 0..LANES {
            sums[lane] += term(a[lane], b[lane]);
        }
    }
    for (lane, (a, b)) in left.remainder().iter().zip(right.remainder()).enumerate() {
        sums[lane] += term(*a, *b);
    }
    together(sums)
}

dispatched! {
    /// The dot product of two vectors of the same length.
    pub fn dot(a: &[f32], b: &[f32]) -> f32 {
        sum_plain(a, b, product)
    }
}

dispatched! {
    /// The dot product with a stored vector of 32-bit numbers.
    pub fn dot_floats(query: &[f32], stored: &[u8]) -> f32 {
        sum(query, stored, wide_float, product)
    }
}

dispatched! {
    /// The square of the distance to one.
    pub fn distance_floats(query: &[f32], stored: &[u8]) -> f32 {
        sum(query, stored, wide_float, square)
    }
}

dispatched! {
    /// The dot product with a stored vector of 16-bit numbers.
    pub fn dot_bfloats(query: &[f32], stored: &[u8]) -> f32 {
        sum(query, stored, narrow_float, product)
    }
}

dispatched! {
    /// The square of the distance to one.
    pub fn distance_bfloats(query: &[f32], stored: &[u8]) -> f32 {
        sum(query, stored, narrow_float, square)
    }
}

dispatched! {
    /// The dot product of vectors of bytes. With the 4096 dimensions a vector
    /// may have the sum stays far from the ends of its type.
    pub fn dot_bytes(query: &[i8], stored: &[u8]) -> i32 {
        query.iter().zip(stored).map(|(a, b)| i32::from(i16::from(*a) * i16::from(*b as i8))).sum()
    }
}

dispatched! {
    /// The square of the distance between vectors of bytes.
    pub fn distance_bytes(query: &[i8], stored: &[u8]) -> i32 {
        query
            .iter()
            .zip(stored)
            .map(|(a, b)| {
                let apart = i32::from(i16::from(*a) - i16::from(*b as i8));
                apart * apart
            })
            .sum()
    }
}

dispatched! {
    /// How many bits differ.
    pub fn hamming(query: &[i8], stored: &[u8]) -> u32 {
        let (queries, storeds) = (query.chunks_exact(8), stored.chunks_exact(8));
        let rest: u32 = queries
            .remainder()
            .iter()
            .zip(storeds.remainder())
            .map(|(a, b)| (*a as u8 ^ *b).count_ones())
            .sum();
        let word = |bytes: &[u8]| u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let whole: u32 = queries
            .zip(storeds)
            .map(|(a, b)| {
                let a = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]].map(|n| n as u8);
                (word(&a) ^ word(b)).count_ones()
            })
            .sum();
        whole + rest
    }
}

/// The square of the length of a vector.
pub fn squares(numbers: &[f32]) -> f32 {
    let mut sums = [0.0f32; LANES];
    for chunk in numbers.chunks(LANES) {
        for (sum, number) in sums.iter_mut().zip(chunk) {
            *sum += number * number;
        }
    }
    together(sums)
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::*;
    use crate::{bfloat16, bfloats};

    /// Every length up to a few times the number of lanes, against loops that
    /// cannot be wrong.
    #[test]
    fn loops_agree_with_plain_ones() {
        let mut random = StdRng::seed_from_u64(7);
        for dims in (0..=3 * LANES + 1).chain([768, 4096]) {
            let numbers = |random: &mut StdRng| -> Vec<f32> {
                (0..dims).map(|_| random.random_range(-1.0..1.0)).collect()
            };
            let (a, b) = (numbers(&mut random), numbers(&mut random));
            let wide: Vec<u8> = b.iter().flat_map(|n| n.to_le_bytes()).collect();
            let narrow: Vec<u8> = b.iter().flat_map(|n| bfloat16(*n).to_le_bytes()).collect();
            let plain = |stored: Vec<f32>, term: fn(f64, f64) -> f64| -> f64 {
                a.iter().zip(stored).map(|(a, b)| term(f64::from(*a), f64::from(b))).sum()
            };
            let dot = |a: f64, b: f64| a * b;
            let apart = |a: f64, b: f64| (a - b) * (a - b);
            for (found, wanted) in [
                (super::dot(&a, &b), plain(b.clone(), dot)),
                (dot_floats(&a, &wide), plain(b.clone(), dot)),
                (distance_floats(&a, &wide), plain(b.clone(), apart)),
                (dot_bfloats(&a, &narrow), plain(bfloats(&narrow).collect(), dot)),
                (distance_bfloats(&a, &narrow), plain(bfloats(&narrow).collect(), apart)),
                (squares(&a), plain(a.clone(), dot)),
            ] {
                assert!((f64::from(found) - wanted).abs() < 1e-3, "{dims}: {found} {wanted}");
            }

            let a: Vec<i8> = (0..dims).map(|_| random.random()).collect();
            let b: Vec<u8> = (0..dims).map(|_| random.random()).collect();
            let pairs = || a.iter().zip(&b).map(|(a, b)| (i64::from(*a), i64::from(*b as i8)));
            assert_eq!(i64::from(dot_bytes(&a, &b)), pairs().map(|(a, b)| a * b).sum());
            assert_eq!(i64::from(distance_bytes(&a, &b)), pairs().map(|(a, b)| (a - b).pow(2)).sum());
            let differing: u32 = a.iter().zip(&b).map(|(a, b)| (*a as u8 ^ b).count_ones()).sum();
            assert_eq!(hamming(&a, &b), differing);
        }
        let ends = [-128i8; 4096];
        assert_eq!(dot_bytes(&ends, &[0x80; 4096]), 4096 * 128 * 128);
        assert_eq!(distance_bytes(&ends, &[127; 4096]), 4096 * 255 * 255);
    }
}
