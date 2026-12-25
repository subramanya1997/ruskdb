//! Operators.

use crate::ast::{BinOp, CmpOp, Expr, ExprKind, UnaryOp};
use crate::error::{Compiled, compile_error};
use crate::ir::{Node, Op, Prim};
use crate::ops::{self, Num};
use crate::types::{self, CLASS_CAST, Ty, ty};

use super::convert::{common, promoted};
use super::{Compiler, How, Typed, invalid, unplaced};

impl<'a> Compiler<'a> {
    pub fn binary(&mut self, op: BinOp, left: &'a Expr, right: &'a Expr, pos: u32) -> Compiled<Typed> {
        if matches!(op, BinOp::Find | BinOp::Match) {
            return self.pattern_test(op, left, right, pos);
        }
        self.mark(pos);
        let a = self.expr(left, None)?;
        let b = self.expr(right, None)?;
        self.arithmetic(op, a, b, pos)
    }

    /// `a op b` once both are compiled.
    pub fn arithmetic(&mut self, op: BinOp, a: Typed, b: Typed, pos: u32) -> Compiled<Typed> {
        if op == BinOp::Add && (a.ty == ty::STRING || b.ty == ty::STRING) {
            return self.concat(a, b, pos);
        }
        let shift = is_shift(op);
        let ty = match operand_type(op, a.ty, b.ty) {
            Some(ty) => ty,
            None => {
                let message = format!(
                    "cannot apply the {} operator [{}] to the types [{}] and [{}]",
                    word(op),
                    ops::symbol(op),
                    a.ty,
                    b.ty
                );
                return compile_error(CLASS_CAST, pos, message);
            }
        };
        if ty.is_def() {
            return Ok(self.typed(Op::MathDef(op, Box::new((a.node, b.node))), ty::DEF, pos));
        }
        if ty == ty::BOOL {
            let two = self.convert_both(a, b, ty, How::Implicit)?;
            return Ok(self.typed(Op::MathDef(op, Box::new(two)), ty, pos));
        }
        let kind = Num::of(ty).unwrap_or(Num::Int);
        let (a, b) = if shift {
            let distance = if b.ty == ty::LONG { How::Explicit } else { How::Implicit };
            (self.convert(a, ty, How::Implicit)?, self.convert(b, ty::INT, distance)?)
        } else {
            self.convert_both(a, b, ty, How::Implicit)?
        };
        // The distance of a shift is an int, but both sides are read alike.
        let b = if shift { super::convert::number(b, ty.base) } else { b };
        if let Some(prim) = self.folded(op, kind, &a.op, &b.op, pos)? {
            return Ok(self.typed(Op::Prim(prim), ty, pos));
        }
        Ok(self.typed(Op::Math(op, kind, Box::new((a, b))), ty, pos))
    }

    /// Joins more than two parts at once: `a + b + c` is one piece of work.
    fn concat(&mut self, a: Typed, b: Typed, pos: u32) -> Compiled<Typed> {
        for side in [&a, &b] {
            if side.ty.is_void() {
                return compile_error(CLASS_CAST, side.pos, "Cannot cast from [void] to [def].");
            }
        }
        let mut parts = match a.node.op {
            Op::Concat(parts) if a.ty == ty::STRING => parts.into_vec(),
            op => vec![Node { op, line: a.node.line }],
        };
        parts.push(b.node);
        Ok(self.typed(Op::Concat(parts.into()), ty::STRING, pos))
    }

    fn pattern_test(&mut self, op: BinOp, left: &'a Expr, right: &'a Expr, pos: u32) -> Compiled<Typed> {
        self.mark(pos);
        let text = self.value(left, ty::STRING, How::Implicit)?;
        let pattern = self.value(right, ty::class(types::PATTERN), How::Implicit)?;
        let two = Box::new((text, pattern));
        Ok(self.typed(if op == BinOp::Find { Op::Find(two) } else { Op::Match(two) }, ty::BOOL, pos))
    }

    pub fn comparison(&mut self, op: CmpOp, left: &'a Expr, right: &'a Expr, pos: u32) -> Compiled<Typed> {
        self.mark(pos);
        let (none, other) = (is_null(left), is_null(right));
        let equality = !matches!(op, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge);
        if none && other && equality {
            return invalid(pos, "extraneous comparison of [null] constants");
        }
        let a = self.expr(left, None)?;
        let b = self.expr(right, None)?;
        if (none || other) && !equality {
            return unplaced(types::ARRAY_INDEX, Some("Index -1 out of bounds for length 0"));
        }
        let Some(ty) = compared_type(op, a.ty, b.ty) else {
            let message = format!(
                "cannot apply the {} operator [{}] to the types [{}] and [{}]",
                comparison_word(op),
                ops::comparison(op),
                a.ty,
                b.ty
            );
            return compile_error(CLASS_CAST, pos, message);
        };
        let op = self.compared(op, a, b, ty)?;
        Ok(self.typed(op, ty::BOOL, pos))
    }

    fn compared(&mut self, op: CmpOp, a: Typed, b: Typed, ty: Ty) -> Compiled<Op> {
        let wanted = matches!(op, CmpOp::Eq | CmpOp::Same);
        if ty.is_def() {
            return Ok(Op::CompareDef(op, Box::new((a.node, b.node))));
        }
        let two = Box::new(self.convert_both(a, b, ty, How::Implicit)?);
        if let (Op::Str(_), Op::Str(_), CmpOp::Same | CmpOp::NotSame) = (&two.0.op, &two.1.op, op) {
            // Two constants are never the same object to Elasticsearch.
            return Ok(Op::Prim(Prim::Bool(!wanted)));
        }
        Ok(match (op, Num::of(ty)) {
            (_, Some(kind)) => Op::Compare(op, kind, two),
            (CmpOp::Same | CmpOp::NotSame, None) => Op::Same(wanted, two),
            _ => Op::Equals(wanted, two),
        })
    }

    pub fn unary(&mut self, op: UnaryOp, inner: &'a Expr, pos: u32) -> Compiled<Typed> {
        if op == UnaryOp::Not {
            let value = self.value(inner, ty::BOOL, How::Implicit)?;
            return Ok(self.typed(Op::Not(Box::new(value)), ty::BOOL, pos));
        }
        self.mark(pos);
        let value = self.expr(inner, None)?;
        if value.ty.is_def() {
            return Ok(self.typed(Op::UnaryDef(op, Box::new(value.node)), ty::DEF, pos));
        }
        let fits = match op {
            UnaryOp::BitNot => matches!(Num::of(value.ty), Some(Num::Int | Num::Long)),
            _ => value.ty.is_numeric(),
        };
        let Some(ty) = promoted(value.ty, ty::INT).filter(|_| fits) else {
            let (name, symbol) = match op {
                UnaryOp::Plus => ("addition", "+"),
                UnaryOp::Minus => ("subtraction", "-"),
                _ => ("bitwise not", "~"),
            };
            let message = format!("cannot apply the {name} operator [{symbol}] to the type [{}]", value.ty);
            return compile_error(CLASS_CAST, pos, message);
        };
        let kind = Num::of(ty).unwrap_or(Num::Int);
        let node = self.convert(value, ty, How::Implicit)?;
        if let Op::Prim(prim) = node.op {
            let folded = ops::unary(op, &prim.value()).ok().as_ref().and_then(Prim::of);
            return Ok(self.typed(Op::Prim(folded.unwrap_or(prim)), ty, pos));
        }
        let op = match op {
            UnaryOp::Plus => return Ok(Typed { node, ty, pos }),
            UnaryOp::Minus => Op::Negate(kind, Box::new(node)),
            _ => Op::BitNot(kind, Box::new(node)),
        };
        Ok(self.typed(op, ty, pos))
    }

    /// Without a type asked for from outside, both branches get the one that
    /// can hold either.
    pub fn conditional(
        &mut self,
        three: [&'a Expr; 3],
        pos: u32,
        wanted: Option<Ty>,
        how: How,
    ) -> Compiled<Typed> {
        let [cond, then, other] = three;
        self.mark(pos);
        let cond = self.value(cond, ty::BOOL, How::Implicit)?;
        let (then_none, other_none) = (is_null(then), is_null(other));
        let mut a = self.expr_as(then, wanted, how)?;
        let mut b = self.expr_as(other, wanted, how)?;
        let ty = match wanted {
            Some(ty) => ty,
            // A literal null takes the type of the other branch.
            None if then_none && b.ty.is_reference() => b.ty,
            None if other_none && a.ty.is_reference() => a.ty,
            None if then_none || other_none => ty::DEF,
            None => common(a.ty, b.ty),
        };
        if then_none && ty.is_reference() {
            a.ty = ty;
        }
        if other_none && ty.is_reference() {
            b.ty = ty;
        }
        // Only a type that was asked for lets primitives be boxed.
        let how = if wanted.is_some() { how } else { How::Implicit };
        let three = Box::new((cond, self.convert(a, ty, how)?, self.convert(b, ty, how)?));
        Ok(self.typed(Op::Cond(three), ty, pos))
    }

    pub fn elvis(
        &mut self,
        left: &'a Expr,
        right: &'a Expr,
        pos: u32,
        wanted: Option<Ty>,
        how: How,
    ) -> Compiled<Typed> {
        if wanted.is_some_and(|ty| ty.is_primitive()) {
            return invalid(pos, "Elvis operator cannot return primitives");
        }
        self.mark(pos);
        let a = self.expr_as(left, wanted, how)?;
        match &a.node.op {
            Op::Null => return invalid(pos, "Extraneous elvis operator. LHS is null."),
            Op::Prim(_) | Op::Str(_) => return invalid(pos, "Extraneous elvis operator. LHS is a constant."),
            _ if a.ty.is_primitive() => {
                return invalid(pos, "Extraneous elvis operator. LHS is a primitive.");
            }
            _ => {}
        }
        let mut b = self.expr_as(right, wanted, how)?;
        if matches!(b.node.op, Op::Null) {
            return invalid(pos, "Extraneous elvis operator. RHS is null.");
        }
        let ty = wanted.unwrap_or_else(|| common(a.ty, b.ty));
        if b.ty.is_primitive() && !ty.is_primitive() {
            b.ty = ty;
        }
        let two = Box::new((self.convert(a, ty, how)?, self.convert(b, ty, how)?));
        Ok(self.typed(Op::Elvis(two), ty, pos))
    }

    pub fn expr_as(&mut self, expr: &'a Expr, wanted: Option<Ty>, how: How) -> Compiled<Typed> {
        let Some(ty) = wanted else { return self.expr(expr, None) };
        let node = self.value(expr, ty, how)?;
        Ok(Typed { node, ty, pos: expr.pos })
    }
}

pub(super) fn is_null(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Null)
}

/// The type an operator works in, or none if it cannot take these operands.
pub(super) fn operand_type(op: BinOp, a: Ty, b: Ty) -> Option<Ty> {
    match op {
        _ if is_shift(op) => {
            let fits = |t: Ty| t.is_def() || matches!(Num::of(t), Some(Num::Int | Num::Long));
            match fits(a) && fits(b) {
                true if a.is_def() || b.is_def() => Some(ty::DEF),
                true => promoted(a, ty::INT),
                false => None,
            }
        }
        BinOp::And | BinOp::Or => whole(a, b),
        BinOp::Xor => bits(a, b),
        _ => promoted(a, b),
    }
}

/// The type `^` works in, and any of `&=`, `|=` and `^=`.
pub(super) fn bits(a: Ty, b: Ty) -> Option<Ty> {
    let logical = !a.is_def() && !b.is_def() && (a == ty::BOOL || b == ty::BOOL);
    if logical { Some(ty::BOOL) } else { whole(a, b) }
}

/// The type of whole numbers for two operands, if one of them is such a type.
fn whole(a: Ty, b: Ty) -> Option<Ty> {
    match (Num::of(a), Num::of(b)) {
        _ if a.is_def() || b.is_def() => Some(ty::DEF),
        (Some(Num::Long), _) | (_, Some(Num::Long)) => Some(ty::LONG),
        (Some(Num::Int), _) | (_, Some(Num::Int)) => Some(ty::INT),
        _ => None,
    }
}

pub(super) fn is_shift(op: BinOp) -> bool {
    matches!(op, BinOp::Shl | BinOp::Shr | BinOp::UShr)
}

fn compared_type(op: CmpOp, a: Ty, b: Ty) -> Option<Ty> {
    if matches!(op, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge) {
        return promoted(a, b);
    }
    match (a.is_primitive() && b.is_primitive(), a.is_def() || b.is_def()) {
        _ if a.is_void() || b.is_void() => None,
        (_, true) => Some(ty::DEF),
        _ if a == b => Some(a),
        (true, _) => promoted(a, b),
        _ => Some(ty::OBJECT),
    }
}

pub(super) fn word(op: BinOp) -> &'static str {
    match op {
        BinOp::Mul => "multiplication",
        BinOp::Div => "division",
        BinOp::Rem => "remainder",
        BinOp::Add => "addition",
        BinOp::Sub => "subtraction",
        BinOp::Shl => "left shift",
        BinOp::Shr => "right shift",
        BinOp::UShr => "unsigned shift",
        BinOp::And => "bitwise and",
        BinOp::Xor => "bitwise xor",
        BinOp::Or => "boolean or",
        BinOp::Find => "find",
        BinOp::Match => "match",
    }
}

pub(super) fn comparison_word(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Lt => "less than",
        CmpOp::Le => "less than or equals",
        CmpOp::Gt => "greater than",
        CmpOp::Ge => "greater than or equals",
        CmpOp::Eq => "equals",
        CmpOp::Ne => "not equals",
        CmpOp::Same => "reference equals",
        CmpOp::NotSame => "reference not equals",
    }
}
