//! Sine, cosine and arc sine to the last bit what Java's `StrictMath` has.
//!
//! The functions of the system differ from machine to machine, and nodes
//! have to agree with each other and with what clients know. The method and
//! its numbers are those of fdlibm: Copyright (C) 1993 by Sun Microsystems,
//! Inc. Permission to use, copy, modify, and distribute this software is
//! freely granted, provided that this notice is preserved.

/// Half pi in two parts, the first with zeros at its end, so that small
/// multiples of it are exact.
pub(crate) const HALF_PI_HIGH: f64 = f64::from_bits(0x3FF9_21FB_5440_0000);
pub(crate) const HALF_PI_LOW: f64 = f64::from_bits(0x3DD0_B461_1A62_6331);
/// The low part in two parts again, for angles next to a multiple.
const HALF_PI_NEXT: f64 = f64::from_bits(0x3DD0_B461_1A60_0000);
const HALF_PI_LAST: f64 = f64::from_bits(0x3BA3_198A_2E03_7073);

/// `first + x * (second + x * (...))`.
fn series<const N: usize>(x: f64, terms: [f64; N]) -> f64 {
    terms.into_iter().rev().reduce(|sum, term| term + x * sum).unwrap_or(0.0)
}

/// Of an angle from 0 to a few turns: the closest multiple of half pi, and
/// what is left to it, with what that lacks.
fn reduced(angle: f64) -> (u32, f64, f64) {
    if angle <= std::f64::consts::FRAC_PI_4 {
        return (0, angle, 0.0);
    }
    let count = (angle * std::f64::consts::FRAC_2_PI + 0.5) as u32;
    let times = f64::from(count);
    let mut rest = angle - times * HALF_PI_HIGH;
    let mut low = times * HALF_PI_LOW;
    let mut found = rest - low;
    let exponent = |x: f64| (x.to_bits() >> 52 & 0x7FF) as i32;
    if exponent(angle) - exponent(found) > 16 {
        let before = rest;
        low = times * HALF_PI_NEXT;
        rest = before - low;
        low = times * HALF_PI_LAST - ((before - rest) - low);
        found = rest - low;
    }
    (count, found, (rest - found) - low)
}

/// For up to a quarter of pi, as is the next.
fn small_sin(x: f64, more: f64) -> f64 {
    const FIRST: f64 = f64::from_bits(0xBFC5_5555_5555_5549);
    const TERMS: [f64; 5] = [
        f64::from_bits(0x3F81_1111_1110_F8A6),
        f64::from_bits(0xBF2A_01A0_19C1_61D5),
        f64::from_bits(0x3EC7_1DE3_57B1_FE7D),
        f64::from_bits(0xBE5A_E5E6_8A2B_9CEB),
        f64::from_bits(0x3DE5_D93A_5ACF_D57C),
    ];
    let square = x * x;
    let cube = square * x;
    let sum = series(square, TERMS);
    if more == 0.0 {
        return x + cube * (FIRST + square * sum);
    }
    x - ((square * (0.5 * more - cube * sum) - more) - cube * FIRST)
}

fn small_cos(x: f64, more: f64) -> f64 {
    const TERMS: [f64; 6] = [
        f64::from_bits(0x3FA5_5555_5555_554C),
        f64::from_bits(0xBF56_C16C_16C1_5177),
        f64::from_bits(0x3EFA_01A0_19CB_1590),
        f64::from_bits(0xBE92_7E4F_809C_52AD),
        f64::from_bits(0x3E21_EE9E_BDB4_B1C4),
        f64::from_bits(0xBDA8_FAE9_BE88_38D4),
    ];
    let square = x * x;
    let rest = square * (square * series(square, TERMS)) - x * more;
    // By the upper half of the number, as this is where Java looks.
    let size = (x.abs().to_bits() >> 32) as u32;
    if size < 0x3FD3_3333 {
        return 1.0 - (0.5 * square - rest);
    }
    let part = match size {
        0x3FE9_0001.. => 0.28125,
        size => f64::from_bits(u64::from(size - 0x0020_0000) << 32),
    };
    (1.0 - part) - ((0.5 * square - part) - rest)
}

pub(crate) fn sin(angle: f64) -> f64 {
    let (count, x, more) = reduced(angle.abs());
    let sin = match count % 4 {
        0 => small_sin(x, more),
        1 => small_cos(x, more),
        2 => -small_sin(x, more),
        _ => -small_cos(x, more),
    };
    if angle < 0.0 { -sin } else { sin }
}

pub(crate) fn cos(angle: f64) -> f64 {
    let (count, x, more) = reduced(angle.abs());
    match count % 4 {
        0 => small_cos(x, more),
        1 => -small_sin(x, more),
        2 => -small_cos(x, more),
        _ => small_sin(x, more),
    }
}

/// What the arc sine of a number adds to it, as a part of it. Its square is
/// given.
fn beyond(square: f64) -> f64 {
    const OVER: [f64; 6] = [
        f64::from_bits(0x3FC5_5555_5555_5555),
        f64::from_bits(0xBFD4_D612_03EB_6F7D),
        f64::from_bits(0x3FC9_C155_0E88_4455),
        f64::from_bits(0xBFA4_8228_B568_8F3B),
        f64::from_bits(0x3F49_EFE0_7501_B288),
        f64::from_bits(0x3F02_3DE1_0DFD_F709),
    ];
    const UNDER: [f64; 5] = [
        1.0,
        f64::from_bits(0xC003_3A27_1C8A_2D4B),
        f64::from_bits(0x4000_2AE5_9C59_8AC8),
        f64::from_bits(0xBFE6_066C_1B8D_0159),
        f64::from_bits(0x3FB3_B8C5_B12E_9282),
    ];
    square * series(square, OVER) / series(square, UNDER)
}

/// What half pi lacks as a number.
const HALF_PI_REST: f64 = f64::from_bits(0x3C91_A626_3314_5C07);

/// For numbers from 0 to 0.975.
pub(crate) fn asin(x: f64) -> f64 {
    use std::f64::consts::FRAC_PI_4;
    if x < 0.5 {
        return x + x * beyond(x * x);
    }
    let half = (1.0 - x) * 0.5;
    let root = half.sqrt();
    let short = f64::from_bits(root.to_bits() & !0xFFFF_FFFF);
    let lacks = (half - short * short) / (root + short);
    let rest = 2.0 * root * beyond(half) - (HALF_PI_REST - 2.0 * lacks);
    FRAC_PI_4 - (rest - (FRAC_PI_4 - 2.0 * short))
}

/// For numbers close to 1, a little less exact, as Lucene has it.
pub(crate) fn steep_asin(x: f64) -> f64 {
    use std::f64::consts::FRAC_PI_2;
    if x >= 1.0 {
        return FRAC_PI_2;
    }
    let half = (1.0 - x) * 0.5;
    let root = half.sqrt();
    let sum = root + root * beyond(half);
    FRAC_PI_2 - ((sum + sum) - HALF_PI_REST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_to_the_functions_of_the_system() {
        let near = |a: f64, b: f64| (a - b).abs() <= 4.5e-16;
        for i in 0..=20_000 {
            let angle = f64::from(i) * 4e-4;
            assert!(near(sin(angle), angle.sin()), "sin {angle}");
            assert!(near(cos(angle), angle.cos()), "cos {angle}");
            assert_eq!((sin(-angle), cos(-angle)), (-sin(angle), cos(angle)));
            let x = f64::from(i) / 20_000.0;
            let found = if x < 0.975 { asin(x) } else { steep_asin(x) };
            assert!(near(found, x.asin()), "asin {x}");
        }
        assert!(sin(f64::NAN).is_nan() && cos(f64::NAN).is_nan() && steep_asin(f64::NAN).is_nan());
    }
}
