//! Literals, and arithmetic on them that is done while compiling.

use crate::ast::BinOp;
use crate::error::{Compiled, compile_error};
use crate::ir::{Op, Prim};
use crate::ops::{self, Num};
use crate::types::{Base, Ty, ty};

use super::{Compiler, Typed, invalid};

impl Compiler<'_> {
    /// Whole numbers become smaller types where one is asked for and they fit.
    pub fn whole_number(&mut self, digits: &str, radix: u32, long: bool, negative: bool, pos: u32, wanted: Option<Ty>) -> Compiled<Typed> {
        let signed = if negative { format!("-{digits}") } else { digits.to_string() };
        if long {
            let Some(value) = read(digits, radix, negative, 64) else {
                return invalid(pos, format!("Invalid long constant [{signed}]."));
            };
            return Ok(self.typed(Op::Prim(Prim::Long(value)), ty::LONG, pos));
        }
        let Some(value) = read(digits, radix, negative, 32) else {
            return invalid(pos, match read(digits, radix, negative, 64) {
                Some(_) => format!(
                    "Invalid int constant [{signed}]. If you want a long constant then change it to [{signed}L]."
                ),
                None => format!("Invalid int constant [{signed}]."),
            });
        };
        let value = value as i32;
        let (prim, ty) = match wanted {
            Some(ty::BYTE) if i8::try_from(value).is_ok() => (Prim::Byte(value as i8), ty::BYTE),
            Some(ty::SHORT) if i16::try_from(value).is_ok() => (Prim::Short(value as i16), ty::SHORT),
            Some(ty::CHAR) if u16::try_from(value).is_ok() => (Prim::Char(value as u16), ty::CHAR),
            _ => (Prim::Int(value), ty::INT),
        };
        Ok(self.typed(Op::Prim(prim), ty, pos))
    }

    pub fn decimal(&mut self, digits: &str, negative: bool, pos: u32) -> Compiled<Typed> {
        let sign = if negative { -1.0 } else { 1.0 };
        let number = digits.trim_end_matches(['f', 'F', 'd', 'D']);
        let (prim, ty) = if digits.ends_with(['f', 'F']) {
            (number.parse::<f32>().map(|v| Prim::Float(v * sign as f32)), ty::FLOAT)
        } else {
            (number.parse::<f64>().map(|v| Prim::Double(v * sign)), ty::DOUBLE)
        };
        match prim {
            Ok(prim) => Ok(self.typed(Op::Prim(prim), ty, pos)),
            Err(_) => invalid(pos, format!("Invalid double constant [{digits}].")),
        }
    }

    /// The result of an operator on two constants, if it can be known now.
    pub fn folded(&self, op: BinOp, kind: Num, a: &Op, b: &Op, pos: u32) -> Compiled<Option<Prim>> {
        let (Op::Prim(a), Op::Prim(b)) = (a, b) else { return Ok(None) };
        match ops::numbers(op, kind, &a.value(), &b.value()) {
            Ok(value) => Ok(Prim::of(&value)),
            Err(thrown) => compile_error(thrown.class, pos, thrown.message.unwrap_or_default()),
        }
    }
}

/// Reads digits as Java does: hexadecimal and octal numbers may use the sign bit.
fn read(digits: &str, radix: u32, negative: bool, bits: u32) -> Option<i64> {
    let value = i128::from_str_radix(digits, radix).ok()?;
    let value = if negative { -value } else { value };
    let half = 1i128 << (bits - 1);
    if (-half..half).contains(&value) {
        return Some(value as i64);
    }
    let wraps = radix != 10 && (0..half * 2).contains(&value);
    wraps.then(|| (value - half * 2) as i64)
}

pub(super) fn zero_like(ty: Ty, value: i32) -> Prim {
    match ty.base {
        Base::Long => Prim::Long(value as i64),
        Base::Float => Prim::Float(value as f32),
        Base::Double => Prim::Double(value as f64),
        _ => Prim::Int(value),
    }
}
