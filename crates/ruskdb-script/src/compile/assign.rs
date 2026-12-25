//! Assignments. What is assigned to is worked out once, even where it is
//! both read and written as in `a.b[i] += 1`.

use crate::api::{self, Method};
use crate::ast::{BinOp, Expr, ExprKind, UnaryOp};
use crate::context::Global;
use crate::error::{Compiled, compile_error};
use crate::ir::{Node, Op, Prim};
use crate::ops;
use crate::types::{CLASS_CAST, LIST, MAP, Ty, ty};

use super::expr::bad_index;
use super::operator::{bits, comparison_word, is_shift, operand_type, word};
use super::{Compiler, How, Typed, invalid};

/// Something that can be assigned to. The nodes are run once.
enum Place {
    Local(u32),
    Global(Global),
    /// An element of an array or list.
    Element(Node, Node),
    /// An element of whatever it turns out to be, with the index's type.
    ElementDef(Node, Node, Ty),
    MapEntry(Node, Node),
    FieldDef(Node, String),
    Setter(Node, Option<&'static Method>, &'static Method),
}

impl<'a> Compiler<'a> {
    pub fn assignment(
        &mut self,
        op: Option<BinOp>,
        target: &'a Expr,
        value: &'a Expr,
        pos: u32,
    ) -> Compiled<Typed> {
        let (place, ty) = self.place(target, pos)?;
        let at = self.line;
        let Some(op) = op else {
            let value = self.expr(value, Some(ty))?;
            // A conversion that has nothing to do leaves its own place behind
            // where the call that stores the value follows at once.
            let idle = value.ty != ty && !value.ty.is_def() && !value.ty.is_primitive();
            let called = matches!(place, Place::Element(..) | Place::MapEntry(..) | Place::Setter(..));
            let at = if idle && called { value.pos } else { at };
            let value = self.convert(value, ty, How::Implicit)?;
            self.mark(at);
            return self.store(place, value, ty, pos);
        };
        let (mut before, place) = self.held(place);
        let current = self.load(&place, ty, target.pos)?;
        let value = self.expr(value, None)?;
        let result = self.combined(op, current, value, ty, pos)?;
        self.mark(at);
        let stored = self.store(place, result, ty, pos)?;
        before.push(stored.node);
        Ok(self.sequence(before, ty, pos))
    }

    /// `a op b` as the type of `a`.
    fn combined(&mut self, op: BinOp, a: Typed, b: Typed, ty: Ty, pos: u32) -> Compiled<Node> {
        if ty.is_def() {
            let b = self.convert(b, ty, How::Implicit)?;
            return Ok(self.node(Op::Compound(op, Box::new((a.node, b)))));
        }
        let Some(within) = compound_type(op, ty, b.ty) else {
            let message = format!(
                "invalid compound assignment: cannot apply [{}=] to types [{}] and [{}]",
                ops::symbol(op),
                ty.in_java(),
                b.ty.in_java()
            );
            return compile_error(CLASS_CAST, pos, message);
        };
        if is_shift(op) && b.ty.is_def() {
            // The type of the distance does not matter for the result.
            let distance = self.convert(b, ty::INT, How::Explicit)?;
            let b = Typed { node: distance, ty: ty::INT, pos };
            let result = self.arithmetic(op, a, b, pos)?;
            return self.convert(result, ty, How::Explicit);
        }
        if within == ty::STRING && ty != ty::STRING {
            return compile_error(CLASS_CAST, pos, format!("Cannot cast from [{ty}] to [{within}]."));
        }
        let result = if within == ty::BOOL {
            let two = self.convert_both(Typed { pos, ..a }, b, within, How::Implicit)?;
            self.typed(Op::MathDef(op, Box::new(two)), within, pos)
        } else {
            self.arithmetic(op, Typed { pos, ..a }, b, pos)?
        };
        self.convert(result, ty, How::Explicit)
    }

    /// `++` and `--`.
    pub fn step(&mut self, target: &'a Expr, by: i32, old: bool, pos: u32) -> Compiled<Typed> {
        let (place, ty) = self.place(target, pos)?;
        let at = self.line;
        let (mut before, place) = self.held(place);
        let mut current = self.load(&place, ty, target.pos)?;
        let kept = old.then(|| self.frame.temporary());
        if let Some(slot) = kept {
            let node = self.node(Op::Set(slot, Box::new(current.node)));
            before.push(node);
            current.node = self.node(Op::Local(slot));
        }
        self.mark(pos);
        let (op, by) = if by > 0 { (BinOp::Add, 1) } else { (BinOp::Sub, 1) };
        let one = super::constant::zero_like(ty, by);
        let one_type = if ops::Num::of(ty).is_some_and(|n| n != ops::Num::Int) { ty } else { ty::INT };
        let one = self.typed(Op::Prim(one), one_type, pos);
        let result = self.combined(op, current, one, ty, pos)?;
        self.mark(at);
        let stored = self.store(place, result, ty, pos)?;
        before.push(stored.node);
        if let Some(slot) = kept {
            let node = self.node(Op::Local(slot));
            before.push(node);
        }
        Ok(self.sequence(before, ty, pos))
    }

    fn sequence(&mut self, mut nodes: Vec<Node>, ty: Ty, pos: u32) -> Typed {
        if nodes.len() == 1
            && let Some(node) = nodes.pop()
        {
            return Typed { node, ty, pos };
        }
        self.typed(Op::Seq(nodes.into()), ty, pos)
    }

    /// Finds what is assigned to, and the type it takes.
    fn place(&mut self, target: &'a Expr, pos: u32) -> Compiled<(Place, Ty)> {
        match &target.kind {
            ExprKind::Name(name) => {
                if let Some(local) = self.frame.find(name) {
                    if !local.writable {
                        return invalid(pos, format!("Variable [{name}] is read-only."));
                    }
                    return Ok((Place::Local(local.slot), local.ty));
                }
                match self.variable(name) {
                    Some(variable) => Ok((Place::Global(variable.global), variable.ty)),
                    None if self.class_named(target).is_some() => {
                        let ty = self.ty_named(name, 0).unwrap_or(ty::DEF);
                        invalid(
                            pos,
                            format!("invalid assignment: cannot write a value to a static type [{ty}]"),
                        )
                    }
                    None => self
                        .expr(target, None)
                        .and_then(|_| invalid(pos, format!("cannot assign to [{name}]"))),
                }
            }
            ExprKind::Field { on, name, safe: false } => {
                if self.path(on).is_some() {
                    self.expr(target, None)?;
                    return invalid(
                        pos,
                        format!("invalid assignment: cannot assign a value to read-only field [{name}]"),
                    );
                }
                let on = self.expr(on, None)?;
                let place = self.field_place(on, name, target.pos)?;
                self.mark(target.pos);
                Ok(place)
            }
            ExprKind::Index(on, at) => {
                let on = self.expr(on, None)?;
                let place = self.element_place(on, at, target.pos)?;
                self.mark(target.pos);
                Ok(place)
            }
            other => {
                invalid(pos, format!("invalid assignment: cannot assign a value to {}", describe(other)))
            }
        }
    }

    fn field_place(&mut self, on: Typed, name: &str, pos: u32) -> Compiled<(Place, Ty)> {
        let ty = on.ty;
        if ty.is_def() {
            return Ok((Place::FieldDef(on.node, name.to_string()), ty::DEF));
        }
        if ty.dims > 0 {
            return match name {
                "length" => invalid(
                    pos,
                    "invalid assignment: cannot assign a value write to read-only field [length] for an array.",
                ),
                _ => invalid(pos, format!("Field [{name}] does not exist for type [{ty}].")),
            };
        }
        let not_found = || invalid(pos, format!("field [{ty}, {name}] not found"));
        let Some(class) = ty.class() else { return not_found() };
        if let Some(setter) = api::setter(class, name) {
            if !setter.returns.is_void() {
                return invalid(pos, format!("Illegal set shortcut on field [{name}] for type [{ty}]."));
            }
            return Ok((Place::Setter(on.node, api::getter(class, name), setter), setter.params[0]));
        }
        if class.is_a(MAP) {
            let key = self.text(name);
            let key = self.node(key);
            return Ok((Place::MapEntry(on.node, key), ty::DEF));
        }
        if class.is_a(LIST) {
            let Ok(at) = name.parse::<i32>() else { return bad_index(name, pos) };
            let at = self.node(Op::Prim(Prim::Int(at)));
            return Ok((Place::Element(on.node, at), ty::DEF));
        }
        not_found()
    }

    fn element_place(&mut self, on: Typed, at: &'a Expr, pos: u32) -> Compiled<(Place, Ty)> {
        if on.ty.is_def() {
            let at = self.expr(at, None)?;
            return Ok((Place::ElementDef(on.node, at.node, at.ty), ty::DEF));
        }
        if on.ty.dims > 0 || on.ty.class().is_some_and(|c| c.is_a(LIST)) {
            let index = self.value(at, ty::INT, How::Implicit)?;
            let ty = if on.ty.dims > 0 { on.ty.element() } else { ty::DEF };
            return Ok((Place::Element(on.node, index), ty));
        }
        if on.ty.class().is_some_and(|c| c.is_a(MAP)) {
            let key = self.value(at, ty::DEF, How::Boxing)?;
            return Ok((Place::MapEntry(on.node, key), ty::DEF));
        }
        invalid(pos, format!("Illegal array access on type [{}].", on.ty))
    }

    /// Keeps the parts of a place in slots, so that they can be used twice.
    fn held(&mut self, place: Place) -> (Vec<Node>, Place) {
        let mut before = Vec::new();
        let mut keep = |c: &mut Self, node: Node| {
            if matches!(node.op, Op::Prim(_) | Op::Str(_)) {
                return node;
            }
            let slot = c.frame.temporary();
            let set = c.node(Op::Set(slot, Box::new(node)));
            before.push(set);
            c.node(Op::Local(slot))
        };
        let place = match place {
            Place::Local(slot) => Place::Local(slot),
            Place::Global(global) => Place::Global(global),
            Place::Element(on, at) => Place::Element(keep(self, on), keep(self, at)),
            Place::ElementDef(on, at, ty) => Place::ElementDef(keep(self, on), keep(self, at), ty),
            Place::MapEntry(on, key) => Place::MapEntry(keep(self, on), keep(self, key)),
            Place::FieldDef(on, name) => Place::FieldDef(keep(self, on), name),
            Place::Setter(on, getter, setter) => Place::Setter(keep(self, on), getter, setter),
        };
        (before, place)
    }

    /// Reads a place whose parts are in slots.
    fn load(&mut self, place: &Place, ty: Ty, pos: u32) -> Compiled<Typed> {
        let op = match place {
            Place::Local(slot) => Op::Local(*slot),
            Place::Global(global) => self.global(*global),
            Place::Element(on, at) => Op::Index(Box::new((again(on), again(at)))),
            Place::ElementDef(on, at, ty) => Op::IndexDef(*ty, Box::new((again(on), again(at)))),
            Place::MapEntry(on, key) => match api::method(MAP, "get", 1) {
                Some(get) => Op::Call(get, Box::new([again(on), again(key)])),
                None => return invalid(pos, "maps have no [get]"),
            },
            Place::FieldDef(on, name) => {
                let site = self.site();
                Op::GetDef { name: name.as_str().into(), on: Box::new(again(on)), site }
            }
            Place::Setter(on, Some(getter), _) => {
                let value = self.typed(Op::Call(getter, Box::new([again(on)])), getter.returns, pos);
                let node = self.convert(value, ty, How::Boxing)?;
                return Ok(Typed { node, ty, pos });
            }
            Place::Setter(_, None, setter) => {
                return invalid(
                    pos,
                    format!("field [{}, {}] cannot be read", setter.class.name(), setter.name),
                );
            }
        };
        Ok(self.typed(op, ty, pos))
    }

    fn store(&mut self, place: Place, value: Node, ty: Ty, pos: u32) -> Compiled<Typed> {
        let op = match place {
            Place::Local(slot) => Op::Set(slot, Box::new(value)),
            Place::Global(global) => Op::SetGlobal(global, Box::new(value)),
            Place::Element(on, at) => Op::SetIndex(Box::new((on, at, value))),
            Place::ElementDef(on, at, ty) => Op::SetIndexDef(ty, Box::new((on, at, value))),
            Place::MapEntry(on, key) => {
                let slot = self.frame.temporary();
                let value = self.node(Op::Set(slot, Box::new(value)));
                return self.called(MAP, "put", vec![on, key, value], slot, ty, pos);
            }
            Place::FieldDef(on, name) => {
                let site = self.site();
                Op::SetDef { name: name.into(), parts: Box::new((on, value)), site }
            }
            Place::Setter(on, _, setter) => {
                let slot = self.frame.temporary();
                let value = self.node(Op::Set(slot, Box::new(value)));
                return self.called(setter.class, setter.name, vec![on, value], slot, ty, pos);
            }
        };
        Ok(self.typed(op, ty, pos))
    }

    /// Stores by calling a method. The value of it all is what was assigned.
    fn called(
        &mut self,
        class: crate::types::ClassId,
        name: &str,
        args: Vec<Node>,
        slot: u32,
        ty: Ty,
        pos: u32,
    ) -> Compiled<Typed> {
        let Some(method) = api::method(class, name, args.len() - 1) else {
            return invalid(pos, format!("member method [{}, {name}] not found", class.name()));
        };
        let call = self.node(Op::Call(method, args.into()));
        let result = self.node(Op::Local(slot));
        Ok(self.typed(Op::Seq(Box::new([call, result])), ty, pos))
    }
}

/// The type `a op= b` is worked out in, or none if it cannot be.
fn compound_type(op: BinOp, a: Ty, b: Ty) -> Option<Ty> {
    match op {
        BinOp::Add if a == ty::STRING || b == ty::STRING => Some(ty::STRING),
        BinOp::And | BinOp::Or | BinOp::Xor => bits(a, b),
        _ => operand_type(op, a, b),
    }
}

/// A second use of a slot or constant.
fn again(node: &Node) -> Node {
    let op = match &node.op {
        Op::Local(slot) => Op::Local(*slot),
        Op::Prim(prim) => Op::Prim(*prim),
        Op::Str(at) => Op::Str(*at),
        _ => Op::Null,
    };
    Node { op, line: node.line }
}

/// An expression in words, for messages about using it wrongly.
pub(super) fn describe(kind: &ExprKind) -> String {
    let operation = |name: &str, symbol: &str| format!("{name} operation [{symbol}]");
    match kind {
        ExprKind::Null => "null constant".into(),
        ExprKind::Bool(value) => format!("boolean constant [{value}]"),
        ExprKind::Int { digits, negative, .. } => {
            format!("numeric constant [{}{digits}]", if *negative { "-" } else { "" })
        }
        ExprKind::Decimal { digits, negative } => {
            format!("decimal constant [{}{digits}]", if *negative { "-" } else { "" })
        }
        ExprKind::Str(text) => format!("string constant [{text}]"),
        ExprKind::Regex { pattern, flags } => format!("regex constant [{pattern}] with flags [{flags}]"),
        ExprKind::Name(name) => format!("variable [{name}]"),
        ExprKind::Binary(op, ..) => operation(word(*op), ops::symbol(*op)),
        ExprKind::Compare(op, ..) => operation(comparison_word(*op), ops::comparison(*op)),
        ExprKind::Logic(true, ..) => operation("boolean and", "&&"),
        ExprKind::Logic(false, ..) => operation("boolean or", "||"),
        ExprKind::InstanceOf(_, ty) => format!("instanceof with target type [{}]", ty.name),
        ExprKind::Unary(op, _) => match op {
            UnaryOp::Plus => operation("addition", "+"),
            UnaryOp::Minus => operation("subtraction", "-"),
            UnaryOp::Not => operation("boolean not", "!"),
            UnaryOp::BitNot => operation("bitwise not", "~"),
        },
        ExprKind::Cond(..) => operation("conditional", "?:"),
        ExprKind::Elvis(..) => operation("elvis", "?:"),
        ExprKind::Assign(..) | ExprKind::Step { .. } => "assignment".into(),
        ExprKind::Cast(ty, _) => format!("explicit cast with target type [{}]", ty.name),
        ExprKind::List(_) => "list initializer".into(),
        ExprKind::Map(_) => "map initializer".into(),
        ExprKind::New(..) => "new object".into(),
        ExprKind::NewArray(..) | ExprKind::ArrayOf(..) => "new array".into(),
        ExprKind::Call(name, args) => format!("function call [{name}/{}]", args.len()),
        ExprKind::Method { name, args, .. } => format!("method call [{name}/{}]", args.len()),
        ExprKind::Field { .. } => "dot operator [.]".into(),
        ExprKind::Index(..) => "brace operator".into(),
        ExprKind::Lambda { .. } => "lambda expression".into(),
        ExprKind::FuncRef { .. } => "method reference".into(),
    }
}
