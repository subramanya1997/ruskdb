//! Making the value of one static type fit another.

use crate::error::{Compiled, compile_error};
use crate::ir::{Node, Op, Prim};
use crate::ops;
use crate::types::{self, Base, CLASS_CAST, ILLEGAL_ARGUMENT, Ty, ty};

use super::{Compiler, Typed, unplaced};

/// How freely types may be changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum How {
    /// Assignments and the like: only what loses nothing.
    Implicit,
    /// The source spells the cast out.
    Explicit,
    /// Arguments, results and elements, where primitives may also be boxed.
    Boxing,
}

impl Compiler<'_> {
    pub fn convert(&mut self, value: Typed, to: Ty, how: How) -> Compiled<Node> {
        let from = value.ty;
        let node = value.node;
        if from == to {
            return Ok(node);
        }
        // A conversion is an instruction of its own. That of a constant is
        // done with here.
        if !(from.is_numeric() && to.is_numeric() && matches!(node.op, Op::Prim(_))) {
            self.mark(value.pos);
        }
        let line = self.line;
        let make = |op: fn(Box<Node>) -> Op, node: Node| Node { op: op(Box::new(node)), line };
        if from.is_void() {
            return self.no_cast(value.pos, from, to);
        }
        if from.is_def() {
            return match to.is_void() {
                true => compile_error(CLASS_CAST, value.pos, "cannot cast from [def] to [void]"),
                false => Ok(Node { op: Op::Cast(to, how == How::Explicit, Box::new(node)), line }),
            };
        }
        if to.is_def() {
            return Ok(node);
        }
        if from.is_numeric() && to.is_numeric() {
            if how != How::Explicit && !ops::widens(from.base, to.base) {
                return self.no_cast(value.pos, from, to);
            }
            return Ok(number(node, to.base));
        }
        let (own, wanted) = (from.unboxed(), to.unboxed());
        if from.is_primitive() && !to.is_primitive() {
            if from == ty::CHAR && to == ty::STRING && how == How::Explicit {
                return Ok(make(Op::CharToString, node));
            }
            if how == How::Boxing {
                if from.boxed().is_a(to) {
                    return Ok(node);
                }
                if wanted.is_numeric() && own.is_numeric() && ops::widens(own.base, wanted.base) {
                    return Ok(number(node, wanted.base));
                }
            }
            return self.no_cast(value.pos, from, to);
        }
        if to.is_primitive() {
            if let (Op::Str(text), ty::CHAR, How::Explicit) = (&node.op, to, how) {
                let text = &self.program.strings[*text as usize];
                return match ops::single_char(text) {
                    Ok(value) => Ok(self.node(Op::Prim(Prim::of(&value).unwrap_or(Prim::Char(0))))),
                    Err(thrown) => unplaced(thrown.class, thrown.message.as_deref()),
                };
            }
            if from == ty::STRING && to == ty::CHAR && how == How::Explicit {
                return Ok(make(Op::StringToChar, node));
            }
            let fits = own == to || (own.is_numeric() && to.is_numeric() && ops::widens(own.base, to.base));
            if how == How::Boxing && own.is_primitive() && fits {
                return Ok(Node { op: Op::Cast(to, false, Box::new(node)), line });
            }
            // A value of class Number or Object may hold what is wanted.
            if how == How::Boxing && to.boxed().is_a(from) {
                return Ok(Node { op: Op::Cast(to, true, Box::new(node)), line });
            }
            return self.no_cast(value.pos, from, to);
        }
        if from.is_a(to) {
            return Ok(node);
        }
        if how == How::Explicit && to.is_a(from) {
            return Ok(Node { op: Op::Check(to, Box::new(node)), line });
        }
        self.no_cast(value.pos, from, to)
    }

    /// Both operands of an operator, which were compiled one after the other.
    pub fn convert_both(&mut self, a: Typed, b: Typed, to: Ty, how: How) -> Compiled<(Node, Node)> {
        let (before, after) = (a.node.line, self.line);
        let a = self.convert(a, to, how)?;
        if after != before {
            self.mark(after);
        }
        Ok((a, self.convert(b, to, how)?))
    }

    fn no_cast<T>(&self, pos: u32, from: Ty, to: Ty) -> Compiled<T> {
        compile_error(CLASS_CAST, pos, format!("Cannot cast from [{from}] to [{to}]."))
    }

    /// The type of a literal `null`, which has none of its own.
    pub fn null_type(&self, pos: u32, wanted: Option<Ty>) -> Compiled<Ty> {
        match wanted {
            Some(ty) if ty.is_primitive() => {
                compile_error(ILLEGAL_ARGUMENT, pos, format!("Cannot cast null to a primitive type [{ty}]."))
            }
            Some(ty) if !ty.is_void() => Ok(ty),
            _ => Ok(ty::OBJECT),
        }
    }
}

/// A number as another type of number. Constants are converted right away.
pub(super) fn number(node: Node, to: Base) -> Node {
    let line = node.line;
    if let Op::Prim(prim) = &node.op {
        if let Some(prim) = Prim::of(&ops::convert(to, &prim.value())) {
            return Node { op: Op::Prim(prim), line };
        }
    }
    Node { op: Op::Convert(to, Box::new(node)), line }
}

/// The type two operands of an arithmetic operator are brought to. If only
/// one is a number, the other will turn out not to be convertible.
pub(super) fn promoted(a: Ty, b: Ty) -> Option<Ty> {
    if a.is_def() || b.is_def() {
        return Some(ty::DEF);
    }
    if !a.is_numeric() && !b.is_numeric() {
        return None;
    }
    let either = |base| (a.base == base && a.is_numeric()) || (b.base == base && b.is_numeric());
    Some(if either(Base::Double) {
        ty::DOUBLE
    } else if either(Base::Float) {
        ty::FLOAT
    } else if either(Base::Long) {
        ty::LONG
    } else {
        ty::INT
    })
}

/// The type of `a ? b : c` if nothing around it asks for one.
pub(super) fn common(a: Ty, b: Ty) -> Ty {
    if a == b {
        return a;
    }
    if a.is_def() || b.is_def() {
        return ty::DEF;
    }
    if let Some(number) = promoted(a, b).filter(|_| a.is_numeric() && b.is_numeric()) {
        // Small types stay small if one holds the other.
        return match (ops::widens(a.base, b.base), ops::widens(b.base, a.base)) {
            (true, _) => b,
            (_, true) => a,
            _ => number,
        };
    }
    if a.is_primitive() || b.is_primitive() {
        return ty::DEF;
    }
    if a.is_a(b) {
        return b;
    }
    if b.is_a(a) { a } else { ty::OBJECT }
}

pub(super) fn is_exception(ty: Ty) -> bool {
    ty.is_a(ty::class(types::EXCEPTION))
}
