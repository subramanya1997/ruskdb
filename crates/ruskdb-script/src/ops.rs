//! Operators and casts on values whose type is only known at run time.

use std::cmp::Ordering;

use crate::api::big;
use crate::ast::{BinOp, CmpOp, UnaryOp};
use crate::error::{Result, arithmetic, class_cast, null_pointer};
use crate::text::Out;
use crate::types::{Base, Ty};
use crate::value::Value;

/// The types arithmetic is done in. Smaller ones are widened to `int` first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Num {
    Int,
    Long,
    Float,
    Double,
}

impl Num {
    pub fn of(ty: Ty) -> Option<Num> {
        if ty.dims > 0 {
            return None;
        }
        match ty.base {
            Base::Byte | Base::Short | Base::Char | Base::Int => Some(Num::Int),
            Base::Long => Some(Num::Long),
            Base::Float => Some(Num::Float),
            Base::Double => Some(Num::Double),
            _ => None,
        }
    }

    fn of_value(value: &Value) -> Option<Num> {
        match value {
            Value::Int(_) | Value::Byte(_) | Value::Short(_) | Value::Char(_) => Some(Num::Int),
            Value::Long(_) => Some(Num::Long),
            Value::Float(_) => Some(Num::Float),
            Value::Double(_) => Some(Num::Double),
            _ => None,
        }
    }
}

pub(crate) fn symbol(op: BinOp) -> &'static str {
    match op {
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        BinOp::UShr => ">>>",
        BinOp::And => "&",
        BinOp::Xor => "^",
        BinOp::Or => "|",
        BinOp::Find => "=~",
        BinOp::Match => "==~",
    }
}

fn by_zero() -> crate::error::Thrown {
    arithmetic("/ by zero")
}

/// Whole numbers wrap around, and shifts use the low bits of the distance.
#[inline]
pub(crate) fn int(op: BinOp, a: i32, b: i32) -> Result<i32> {
    Ok(match op {
        BinOp::Add => a.wrapping_add(b),
        BinOp::Sub => a.wrapping_sub(b),
        BinOp::Mul => a.wrapping_mul(b),
        BinOp::Div if b == 0 => return Err(by_zero()),
        BinOp::Div => a.wrapping_div(b),
        BinOp::Rem if b == 0 => return Err(by_zero()),
        BinOp::Rem => a.wrapping_rem(b),
        BinOp::Shl => a.wrapping_shl(b as u32),
        BinOp::Shr => a.wrapping_shr(b as u32),
        BinOp::UShr => (a as u32).wrapping_shr(b as u32) as i32,
        BinOp::And => a & b,
        BinOp::Xor => a ^ b,
        BinOp::Or => a | b,
        BinOp::Find | BinOp::Match => 0,
    })
}

#[inline]
pub(crate) fn long(op: BinOp, a: i64, b: i64) -> Result<i64> {
    Ok(match op {
        BinOp::Add => a.wrapping_add(b),
        BinOp::Sub => a.wrapping_sub(b),
        BinOp::Mul => a.wrapping_mul(b),
        BinOp::Div if b == 0 => return Err(by_zero()),
        BinOp::Div => a.wrapping_div(b),
        BinOp::Rem if b == 0 => return Err(by_zero()),
        BinOp::Rem => a.wrapping_rem(b),
        BinOp::Shl => a.wrapping_shl(b as u32),
        BinOp::Shr => a.wrapping_shr(b as u32),
        BinOp::UShr => (a as u64).wrapping_shr(b as u32) as i64,
        BinOp::And => a & b,
        BinOp::Xor => a ^ b,
        BinOp::Or => a | b,
        BinOp::Find | BinOp::Match => 0,
    })
}

#[inline]
pub(crate) fn double(op: BinOp, a: f64, b: f64) -> f64 {
    match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => a / b,
        BinOp::Rem => a % b,
        _ => f64::NAN,
    }
}

#[inline]
pub(crate) fn float(op: BinOp, a: f32, b: f32) -> f32 {
    match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => a / b,
        BinOp::Rem => a % b,
        _ => f32::NAN,
    }
}

fn to_f32(v: &Value) -> f32 {
    match v {
        Value::Float(v) => *v,
        Value::Double(v) => *v as f32,
        _ => v.to_i64() as f32,
    }
}

/// Arithmetic on two numbers in the wider of their types.
pub(crate) fn numbers(op: BinOp, kind: Num, a: &Value, b: &Value) -> Result {
    Ok(match kind {
        Num::Int => Value::Int(int(op, a.to_i32(), b.to_i32())?),
        Num::Long => Value::Long(long(op, a.to_i64(), b.to_i64())?),
        Num::Float => Value::Float(float(op, to_f32(a), to_f32(b))),
        Num::Double => Value::Double(double(op, a.to_f64(), b.to_f64())),
    })
}

fn no_value(name: &str) -> crate::error::Thrown {
    null_pointer(format!("Cannot invoke \"Object.getClass()\" because \"{name}\" is null"))
}

#[cold]
fn cannot_apply(op: &str, a: &Value, b: &Value) -> crate::error::Thrown {
    // Primitives of different kinds are first tried as numbers.
    let kind = match (a, b) {
        (Value::Bool(_), other) | (other, Value::Bool(_)) => Num::of_value(other),
        _ => None,
    };
    if let Some(kind) = kind {
        let name = ["Integer", "Long", "Float", "Double"][kind as usize];
        return class_cast(format!("Cannot cast java.lang.Boolean to java.lang.{name}"));
    }
    class_cast(format!(
        "Cannot apply [{op}] operation to types [{}] and [{}].",
        a.class_name(),
        b.class_name()
    ))
}

/// `a op b` where at least one of them is `def`.
#[inline]
pub(crate) fn binary(op: BinOp, a: &Value, b: &Value) -> Result {
    if let (Some(x), Some(y)) = (Num::of_value(a), Num::of_value(b)) {
        let shift = matches!(op, BinOp::Shl | BinOp::Shr | BinOp::UShr);
        let kind = if shift { x } else { x.max(y) };
        if kind >= Num::Float && is_whole_only(op) {
            return Err(whole_only(op, kind));
        }
        return numbers(op, kind, a, b);
    }
    others(op, a, b)
}

/// The big numbers count as what the other operand is, or else as `int`.
fn plain_numbers(a: &Value, b: &Value) -> Option<(Value, Value)> {
    let kind = Num::of_value(a).or(Num::of_value(b)).unwrap_or(Num::Int);
    Some((plain_number(a, kind)?, plain_number(b, kind)?))
}

fn plain_number(v: &Value, kind: Num) -> Option<Value> {
    if Num::of_value(v).is_some() {
        return Some(v.clone());
    }
    let number = big::to_f64(v)?;
    Some(match kind {
        Num::Int => Value::Int(big::low_bits(v) as i32),
        Num::Long => Value::Long(big::low_bits(v)),
        Num::Float => Value::Float(number as f32),
        Num::Double => Value::Double(number),
    })
}

fn is_whole_only(op: BinOp) -> bool {
    !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem)
}

#[cold]
fn whole_only(op: BinOp, kind: Num) -> crate::error::Thrown {
    let name = if kind == Num::Float { "float" } else { "double" };
    class_cast(match op {
        BinOp::Shl | BinOp::Shr | BinOp::UShr => {
            format!("Cannot apply [{}] operation to type [{name}]", symbol(op))
        }
        // Elasticsearch names float in both cases.
        _ => format!("Cannot apply [{}] operation to type [float]", symbol(op)),
    })
}

fn others(op: BinOp, a: &Value, b: &Value) -> Result {
    if op == BinOp::Add && (matches!(a, Value::Str(_)) || matches!(b, Value::Str(_))) {
        let mut out = Out::new();
        a.show(&mut out)?;
        b.show(&mut out)?;
        return Ok(Value::str(out.finish()));
    }
    if a.is_null() {
        return Err(no_value("left"));
    }
    if b.is_null() {
        return Err(no_value("right"));
    }
    match (op, a, b) {
        (BinOp::And, Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a & b)),
        (BinOp::Or, Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a | b)),
        (BinOp::Xor, Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a ^ b)),
        _ => {
            if let Some((a, b)) = plain_numbers(a, b) {
                return binary(op, &a, &b);
            }
            let other =
                [a, b].into_iter().find(|v| !matches!(v, Value::Bool(_)) && Num::of_value(v).is_none());
            match other {
                Some(v) if is_whole_only(op) => {
                    Err(class_cast(format!("Cannot convert [{}] to an integral value.", v.class_name())))
                }
                _ => Err(cannot_apply(symbol(op), a, b)),
            }
        }
    }
}

/// `a op= b` keeps the type `a` had: adding 2.5 to 5 leaves 7.
pub(crate) fn compound(op: BinOp, a: &Value, b: &Value) -> Result {
    let result = binary(op, a, b)?;
    match (Num::of_value(a), Num::of_value(&result)) {
        (Some(_), Some(_)) => Ok(like(a, &result)),
        _ => Ok(result),
    }
}

/// A number converted to the type of another.
fn like(model: &Value, number: &Value) -> Value {
    match model {
        Value::Byte(_) => convert(Base::Byte, number),
        Value::Short(_) => convert(Base::Short, number),
        Value::Char(_) => convert(Base::Char, number),
        Value::Int(_) => convert(Base::Int, number),
        Value::Long(_) => convert(Base::Long, number),
        Value::Float(_) => convert(Base::Float, number),
        _ => convert(Base::Double, number),
    }
}

/// Converts between numeric types as a Java cast does.
#[inline]
pub(crate) fn convert(to: Base, v: &Value) -> Value {
    match to {
        Base::Double => Value::Double(v.to_f64()),
        Base::Float => Value::Float(to_f32(v)),
        Base::Long => Value::Long(v.to_i64()),
        Base::Int => Value::Int(v.to_i32()),
        Base::Short => Value::Short(v.to_i32() as i16),
        Base::Byte => Value::Byte(v.to_i32() as i8),
        Base::Char => Value::Char(v.to_i32() as u16),
        _ => v.clone(),
    }
}

pub(crate) fn unary(op: UnaryOp, v: &Value) -> Result {
    let sign = match op {
        UnaryOp::Plus => "+",
        UnaryOp::Minus => "-",
        _ => "~",
    };
    let kind = match Num::of_value(v) {
        Some(kind) => kind,
        None if v.is_null() => return Err(no_value("args[0]")),
        None => {
            if let Some(number) = plain_number(v, Num::Int) {
                return unary(op, &number);
            }
            return Err(class_cast(format!("Cannot apply [{sign}] operation to type [{}].", v.class_name())));
        }
    };
    Ok(match (op, kind) {
        (UnaryOp::Minus, Num::Int) => Value::Int(v.to_i32().wrapping_neg()),
        (UnaryOp::Minus, Num::Long) => Value::Long(v.to_i64().wrapping_neg()),
        (UnaryOp::Minus, Num::Float) => Value::Float(-(v.to_f64() as f32)),
        (UnaryOp::Minus, Num::Double) => Value::Double(-v.to_f64()),
        (UnaryOp::Plus, Num::Int) => Value::Int(v.to_i32()),
        (UnaryOp::Plus, _) => v.clone(),
        (_, Num::Int) => Value::Int(!v.to_i32()),
        (_, Num::Long) => Value::Long(!v.to_i64()),
        _ => {
            let name = if kind == Num::Float { "float" } else { "double" };
            return Err(class_cast(format!("Cannot apply not [~] to type [{name}]")));
        }
    })
}

#[inline]
fn holds(op: CmpOp, order: Option<Ordering>) -> bool {
    match (op, order) {
        (CmpOp::Ne | CmpOp::NotSame, order) => order != Some(Ordering::Equal),
        (_, None) => false,
        (CmpOp::Lt, Some(o)) => o.is_lt(),
        (CmpOp::Le, Some(o)) => o.is_le(),
        (CmpOp::Gt, Some(o)) => o.is_gt(),
        (CmpOp::Ge, Some(o)) => o.is_ge(),
        (_, Some(o)) => o.is_eq(),
    }
}

#[inline]
pub(crate) fn compare_f64(op: CmpOp, a: f64, b: f64) -> bool {
    holds(op, a.partial_cmp(&b))
}

#[inline]
pub(crate) fn compare_i64(op: CmpOp, a: i64, b: i64) -> bool {
    holds(op, Some(a.cmp(&b)))
}

/// `a op b` where at least one of them is `def`.
#[inline]
pub(crate) fn compare(op: CmpOp, a: &Value, b: &Value) -> Result<bool> {
    if let (Some(x), Some(y)) = (Num::of_value(a), Num::of_value(b)) {
        return Ok(match x.max(y) {
            Num::Int | Num::Long => compare_i64(op, a.to_i64(), b.to_i64()),
            Num::Float => compare_f64(op, a.to_f64() as f32 as f64, b.to_f64() as f32 as f64),
            Num::Double => compare_f64(op, a.to_f64(), b.to_f64()),
        });
    }
    match op {
        CmpOp::Eq => Ok(equals(a, b)),
        CmpOp::Ne => Ok(!equals(a, b)),
        CmpOp::Same => Ok(a.same(b)),
        CmpOp::NotSame => Ok(!a.same(b)),
        _ if a.is_null() => Err(no_value("left")),
        _ if b.is_null() => Err(no_value("right")),
        _ => match plain_numbers(a, b) {
            Some((a, b)) => compare(op, &a, &b),
            None => Err(cannot_apply(comparison(op), a, b)),
        },
    }
}

pub(crate) fn comparison(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
        CmpOp::Eq => "==",
        CmpOp::Ne => "!=",
        CmpOp::Same => "===",
        CmpOp::NotSame => "!==",
    }
}

/// `==` on `def`: numbers by value, everything else by `equals`.
pub(crate) fn equals(a: &Value, b: &Value) -> bool {
    match (Num::of_value(a), Num::of_value(b)) {
        (Some(x), Some(y)) if x.max(y) >= Num::Float => a.to_f64() == b.to_f64(),
        (Some(_), Some(_)) => a.to_i64() == b.to_i64(),
        _ => match plain_numbers(a, b) {
            Some((a, b)) => equals(&a, &b),
            None => a.equals(b),
        },
    }
}

/// Whether a number of type `from` fits `to` without a cast.
pub(crate) fn widens(from: Base, to: Base) -> bool {
    use Base::*;
    match from {
        Byte => matches!(to, Byte | Short | Int | Long | Float | Double),
        Short => matches!(to, Short | Int | Long | Float | Double),
        Char => matches!(to, Char | Int | Long | Float | Double),
        Int => matches!(to, Int | Long | Float | Double),
        Long => matches!(to, Long | Float | Double),
        Float => matches!(to, Float | Double),
        Double => to == Double,
        _ => false,
    }
}

fn base_of(v: &Value) -> Base {
    v.runtime_type().map_or(Base::Void, |t| t.unboxed().base)
}

/// Casts a `def` to a type, as written out (`explicit`) or as an assignment
/// or argument requires.
pub(crate) fn cast(v: Value, to: Ty, explicit: bool) -> Result {
    if to.is_def() || to.is_void() {
        return Ok(v);
    }
    let target = to.unboxed();
    if !target.is_primitive() {
        return reference(v, to, explicit);
    }
    let boxed = target != to;
    if v.is_null() {
        return if boxed { Ok(v) } else { Err(no_value("value")) };
    }
    if target.base == Base::Boolean {
        return match v {
            Value::Bool(_) => Ok(v),
            _ if boxed => Err(no_cast(&v, "implicitly", to)),
            _ => Err(class_cast(format!("cannot cast def [{}] to boolean", v.plain_name()))),
        };
    }
    let from = base_of(&v);
    if from == target.base {
        return Ok(v);
    }
    if Num::of_value(&v).is_some() && (explicit || widens(from, target.base)) {
        return Ok(convert(target.base, &v));
    }
    if let (true, Base::Char, Value::Str(text)) = (explicit, target.base, &v) {
        return single_char(text.as_str());
    }
    let how = if explicit || boxed { "explicitly" } else { "implicitly" };
    Err(no_cast(&v, how, to))
}

fn no_cast(v: &Value, how: &str, to: Ty) -> crate::error::Thrown {
    class_cast(format!("cannot {how} cast def [{}] to {to}", v.plain_name()))
}

/// `(char)'a'`.
pub(crate) fn single_char(text: &str) -> Result {
    let mut units = text.encode_utf16();
    match (units.next(), units.next()) {
        (Some(unit), None) => Ok(Value::Char(unit)),
        _ => Err(class_cast("cannot cast java.lang.String with length not equal to one to char")),
    }
}

fn reference(v: Value, to: Ty, explicit: bool) -> Result {
    if v.is_null() || v.is_a(to) {
        return Ok(v);
    }
    if to == crate::types::ty::STRING {
        return match v {
            Value::Char(unit) if explicit => Ok(Value::str(String::from_utf16_lossy(&[unit]))),
            _ => Err(no_cast(&v, if explicit { "explicitly" } else { "implicitly" }, to)),
        };
    }
    Err(wrong_class(&v, to))
}

/// What Java says when a value is not of the class it is cast to.
pub(crate) fn wrong_class(v: &Value, to: Ty) -> crate::error::Thrown {
    let (from, to) = (v.class_name(), to.to_string());
    let modules = if from.starts_with("java.") && to.starts_with("java.") {
        format!(" ({from} and {to} are in module java.base of loader 'bootstrap')")
    } else {
        String::new()
    };
    class_cast(format!("class {from} cannot be cast to class {to}{modules}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ty;

    #[test]
    fn whole_numbers_wrap_and_do_not_divide_by_zero() {
        assert_eq!(int(BinOp::Add, i32::MAX, 1).unwrap(), i32::MIN);
        assert_eq!(int(BinOp::Div, i32::MIN, -1).unwrap(), i32::MIN);
        assert_eq!(int(BinOp::Rem, i32::MIN, -1).unwrap(), 0);
        assert!(int(BinOp::Div, 1, 0).is_err());
        assert!(long(BinOp::Rem, 1, 0).is_err());
        assert_eq!(int(BinOp::Shl, 1, 33).unwrap(), 2);
        assert_eq!(int(BinOp::UShr, -5, 28).unwrap(), 15);
    }

    #[test]
    fn compound_assignment_keeps_the_type() {
        let sum = compound(BinOp::Add, &Value::Int(5), &Value::Double(2.5)).unwrap();
        assert!(matches!(sum, Value::Int(7)));
    }

    #[test]
    fn implicit_casts_only_widen() {
        assert!(cast(Value::Long(5), ty::INT, false).is_err());
        assert!(matches!(cast(Value::Long(5), ty::INT, true), Ok(Value::Int(5))));
        assert!(matches!(cast(Value::Int(5), ty::DOUBLE, false), Ok(Value::Double(v)) if v == 5.0));
    }
}
