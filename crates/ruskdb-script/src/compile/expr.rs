//! Expressions: values, fields and elements.

use crate::api;
use crate::ast::{Expr, ExprKind, TypeName};
use crate::context::Global;
use crate::error::{Compiled, compile_error};
use crate::ir::{Node, Op, Prim};
use crate::ready::Ready;
use crate::types::{self, CLASS_CAST, ClassId, LIST, MAP, Ty, ty};

use super::{Compiler, How, Typed, invalid, place_of, unplaced};

impl<'a> Compiler<'a> {
    /// The value of an expression as a type.
    pub fn value(&mut self, expr: &'a Expr, to: Ty, how: How) -> Compiled<Node> {
        let value = self.expr_for(expr, Some(to), how)?;
        self.convert(value, to, how)
    }

    /// An expression with the type it has of its own. `wanted` decides where
    /// it could have several: numbers, `null`, and the branches of `?:`.
    pub fn expr(&mut self, expr: &'a Expr, wanted: Option<Ty>) -> Compiled<Typed> {
        self.expr_for(expr, wanted, How::Implicit)
    }

    fn expr_for(&mut self, expr: &'a Expr, wanted: Option<Ty>, how: How) -> Compiled<Typed> {
        let level = self.level;
        self.level += 1;
        self.deepest = self.deepest.max(self.level);
        let result = self.expr_inner(expr, wanted, how);
        self.level = level;
        result
    }

    fn expr_inner(&mut self, expr: &'a Expr, wanted: Option<Ty>, how: How) -> Compiled<Typed> {
        let pos = expr.pos;
        match &expr.kind {
            ExprKind::Null => {
                let ty = self.null_type(pos, wanted)?;
                Ok(self.typed(Op::Null, ty, pos))
            }
            ExprKind::Bool(value) => Ok(self.typed(Op::Prim(Prim::Bool(*value)), ty::BOOL, pos)),
            ExprKind::Int { digits, radix, long, negative } => {
                self.whole_number(digits, *radix, *long, *negative, pos, wanted)
            }
            ExprKind::Decimal { digits, negative } => self.decimal(digits, *negative, pos),
            ExprKind::Str(text) => {
                let op = self.text(text);
                Ok(self.typed(op, ty::STRING, pos))
            }
            ExprKind::Regex { pattern, flags } => self.regex(pattern, flags, pos),
            ExprKind::Name(name) => self.name(name, expr),
            ExprKind::Binary(op, a, b) => self.binary(*op, a, b, pos),
            ExprKind::Compare(op, a, b) => self.comparison(*op, a, b, pos),
            ExprKind::Logic(and, a, b) => {
                let two = Box::new((
                    self.value(a, ty::BOOL, How::Implicit)?,
                    self.value(b, ty::BOOL, How::Implicit)?,
                ));
                Ok(self.typed(if *and { Op::And(two) } else { Op::Or(two) }, ty::BOOL, pos))
            }
            ExprKind::InstanceOf(inner, ty) => {
                let value = self.expr(inner, None)?;
                let ty = self.type_named(ty, pos)?;
                Ok(self.typed(Op::InstanceOf(ty.boxed(), Box::new(value.node)), ty::BOOL, pos))
            }
            ExprKind::Unary(op, inner) => self.unary(*op, inner, pos),
            ExprKind::Cond(a, b, c) => self.conditional([a, b, c], pos, wanted, how),
            ExprKind::Elvis(a, b) => self.elvis(a, b, pos, wanted, how),
            ExprKind::Assign(op, target, value) => self.assignment(*op, target, value, pos),
            ExprKind::Step { target, by, old } => self.step(target, *by, *old, pos),
            ExprKind::Cast(name, inner) => {
                let Some(ty) = self.ty_named(&name.name, name.dims) else {
                    return invalid(pos, format!("cannot resolve type [{}]", name.name));
                };
                let node = self.value(inner, ty, How::Explicit)?;
                Ok(Typed { node, ty, pos })
            }
            ExprKind::List(items) => {
                self.mark(pos);
                let items = self.values(items, ty::DEF)?;
                Ok(self.typed(Op::List(items), ty::class(types::ARRAY_LIST), pos))
            }
            ExprKind::Map(entries) => {
                self.mark(pos);
                let mut nodes = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    nodes.push((
                        self.value(key, ty::DEF, How::Boxing)?,
                        self.value(value, ty::DEF, How::Boxing)?,
                    ));
                }
                Ok(self.typed(Op::Map(nodes.into()), ty::class(types::HASH_MAP), pos))
            }
            ExprKind::New(name, args) => self.create(name, args, pos),
            ExprKind::NewArray(name, sizes) => {
                let ty = self.type_named(name, pos)?;
                self.mark(pos);
                let sizes = self.values(sizes, ty::INT)?;
                Ok(self.typed(Op::NewArray(ty.element(), sizes), ty, pos))
            }
            ExprKind::ArrayOf(name, items) => {
                let ty = self.type_named(name, pos)?;
                self.mark(pos);
                let items = self.values(items, ty.element())?;
                Ok(self.typed(Op::ArrayOf(ty.element(), items), ty, pos))
            }
            ExprKind::Call(name, args) => self.call(name, args, pos),
            ExprKind::Method { on, name, args, safe } => self.method(on, name, args, *safe, pos),
            ExprKind::Field { on, name, safe } => self.field(expr, on, name, *safe),
            ExprKind::Index(on, at) => self.index(on, at, pos),
            ExprKind::Lambda { params, body, expression } => {
                self.lambda(params, body, *expression, pos, wanted)
            }
            ExprKind::FuncRef { on, name } => self.reference(on, name, pos, wanted),
        }
    }

    fn values(&mut self, items: &'a [Expr], ty: Ty) -> Compiled<Box<[Node]>> {
        items.iter().map(|item| self.value(item, ty, How::Boxing)).collect()
    }

    fn regex(&mut self, pattern: &str, flags: &str, pos: u32) -> Compiled<Typed> {
        let bits = match crate::regexes::read_flags(flags) {
            Ok(bits) => bits,
            Err(flag) => return invalid(pos, format!("invalid regular expression: unknown flag [{flag}]")),
        };
        let compiled = match crate::regexes::Pattern::new(pattern, bits) {
            Ok(compiled) => compiled,
            Err(why) => {
                return compile_error(types::PATTERN_SYNTAX, pos, format!("Error compiling regex: {why}"));
            }
        };
        Ok(self.ready(Ready::Pattern(compiled), types::PATTERN, pos))
    }

    pub fn ready(&mut self, constant: Ready, class: ClassId, pos: u32) -> Typed {
        self.program.ready.push(constant);
        let at = self.program.ready.len() as u32 - 1;
        self.typed(Op::Ready(at), ty::class(class), pos)
    }

    fn name(&mut self, name: &str, expr: &Expr) -> Compiled<Typed> {
        if let Some(local) = self.frame.find(name) {
            return Ok(self.typed(Op::Local(local.slot), local.ty, expr.pos));
        }
        if let Some(variable) = self.variable(name) {
            let op = self.global(variable.global);
            return Ok(self.typed(op, variable.ty, expr.pos));
        }
        self.unresolved(name, expr.pos)
    }

    fn unresolved<T>(&self, path: &str, pos: u32) -> Compiled<T> {
        match self.ty_named(path, 0) {
            Some(ty) => invalid(pos, format!("value required: instead found unexpected type [{ty}]")),
            None => invalid(pos, format!("cannot resolve symbol [{path}]")),
        }
    }

    fn create(&mut self, name: &TypeName, args: &'a [Expr], pos: u32) -> Compiled<Typed> {
        let ty = self.type_named(name, pos)?;
        let Some(method) = ty.class().and_then(|class| api::constructor(class, args.len())) else {
            return invalid(pos, format!("constructor [{ty}, <init>/{}] not found", args.len()));
        };
        self.mark(pos);
        let args = self.arguments(args, &method.params)?;
        let op = if super::convert::is_exception(ty) {
            Op::Exception(method.class, args)
        } else {
            Op::Call(method, args)
        };
        Ok(self.typed(op, ty, pos))
    }

    // Fields.

    fn field(&mut self, expr: &'a Expr, on: &'a Expr, name: &str, safe: bool) -> Compiled<Typed> {
        let pos = expr.pos;
        if let Some(path) = self.path(expr) {
            let Some(class) = self.class_named(on) else { return self.unresolved(&path, pos) };
            if self.ty_named(&path, 0).is_some() {
                return self.unresolved(&path, pos);
            }
            let Some(constant) = class.class().and_then(|id| api::constant(id, name)) else {
                return invalid(pos, format!("field [{class}, {name}] not found"));
            };
            self.mark(pos);
            return Ok(self.typed(Op::Constant(constant), constant.ty, pos));
        }
        if let Some(found) = self.shortcut(on, name, pos) {
            return Ok(found);
        }
        let value = self.expr(on, None)?;
        if !safe {
            return self.read_field(value.node, value.ty, name, pos);
        }
        self.null_safe(value, |c, node, ty| c.read_field(node, ty, name, pos))
    }

    /// `a?.b`: goes on with what `a` is unless that is null.
    pub fn null_safe(
        &mut self,
        value: Typed,
        access: impl FnOnce(&mut Self, Node, Ty) -> Compiled<Typed>,
    ) -> Compiled<Typed> {
        self.mark(value.pos);
        let slot = self.frame.temporary();
        let held = self.node(Op::Local(slot));
        let result = access(self, held, value.ty)?;
        if result.ty.is_primitive() {
            return unplaced(types::ILLEGAL_ARGUMENT, Some("Result of null safe operator must be nullable"));
        }
        let op = Op::IfPresent(slot, Box::new((value.node, result.node)));
        Ok(self.typed(op, result.ty, result.pos))
    }

    /// `params.name` and `doc['name'].value`, which are looked up once.
    fn shortcut(&mut self, on: &Expr, name: &str, pos: u32) -> Option<Typed> {
        if self.is_global(on, Global::Params)
            && let Some(op) = self.param(name)
        {
            self.mark(pos);
            return Some(self.typed(op, ty::DEF, pos));
        }
        let field = self.doc_field(on)?;
        let op: fn(u32) -> Op = match name {
            "value" => Op::DocValue,
            "length" => Op::DocSize,
            "empty" => Op::DocEmpty,
            _ => return None,
        };
        self.mark(pos);
        Some(self.typed(op(field), ty::DEF, pos))
    }

    pub fn is_global(&self, expr: &Expr, global: Global) -> bool {
        match &expr.kind {
            ExprKind::Name(name) => {
                self.frame.find(name).is_none() && self.variable(name).is_some_and(|v| v.global == global)
            }
            _ => false,
        }
    }

    /// The number of the field if this is `doc['name']` or `doc.name`.
    pub fn doc_field(&mut self, expr: &Expr) -> Option<u32> {
        let (doc, name) = match &expr.kind {
            ExprKind::Index(doc, at) => match &at.kind {
                ExprKind::Str(name) => (doc, name),
                _ => return None,
            },
            ExprKind::Field { on, name, safe: false } if name != "empty" => (on, name),
            _ => return None,
        };
        if !self.is_global(doc, Global::Doc) {
            return None;
        }
        let pos = if let ExprKind::Index(_, at) = &expr.kind { at.pos } else { expr.pos };
        Some(self.document_field(name, pos))
    }

    fn document_field(&mut self, name: &str, pos: u32) -> u32 {
        self.program.uses.doc = true;
        let fields = &mut self.program.fields;
        let at = fields.iter().position(|(own, _)| **own == *name).unwrap_or_else(|| {
            fields.push((name.into(), pos));
            fields.len() - 1
        });
        at as u32
    }

    /// `params.name`, if it can be looked up without the map.
    fn param(&mut self, name: &str) -> Option<Op> {
        if self.context.lookups().contains(&name) {
            return Some(match name {
                "_source" => {
                    self.program.uses.source = true;
                    Op::Source
                }
                "_fields" => Op::Global(Global::Stored),
                _ => self.global(Global::Doc),
            });
        }
        self.params_by_name.then(|| Op::Param(place_of(&mut self.program.params, name)))
    }

    pub fn read_field(&mut self, on: Node, ty: Ty, name: &str, pos: u32) -> Compiled<Typed> {
        self.mark(pos);
        if ty.is_def() {
            let site = self.site();
            return Ok(self.typed(Op::GetDef { name: name.into(), on: Box::new(on), site }, ty::DEF, pos));
        }
        if ty.dims > 0 {
            return match name {
                "length" => Ok(self.typed(Op::ArrayLength(Box::new(on)), ty::INT, pos)),
                _ => invalid(pos, format!("Field [{name}] does not exist for type [{ty}].")),
            };
        }
        let Some(class) = ty.boxed().class() else {
            return invalid(pos, format!("field [{ty}, {name}] not found"));
        };
        if let Some(getter) = api::getter(class, name) {
            if api::setter(class, name).is_some_and(|setter| !setter.returns.is_void()) {
                return invalid(pos, format!("Illegal set shortcut on field [{name}] for type [{ty}]."));
            }
            return Ok(self.typed(Op::Call(getter, Box::new([on])), getter.returns, pos));
        }
        if class.is_a(MAP) {
            let key = self.text(name);
            let key = self.node(key);
            return self.map_get(on, key, pos);
        }
        if class.is_a(LIST) {
            let Ok(at) = name.parse::<i32>() else { return bad_index(name, pos) };
            let at = self.node(Op::Prim(Prim::Int(at)));
            return Ok(self.typed(Op::Index(Box::new((on, at))), ty::DEF, pos));
        }
        invalid(pos, format!("field [{ty}, {name}] not found"))
    }

    fn map_get(&mut self, on: Node, key: Node, pos: u32) -> Compiled<Typed> {
        match api::method(MAP, "get", 1) {
            Some(get) => Ok(self.typed(Op::Call(get, Box::new([on, key])), ty::DEF, pos)),
            None => invalid(pos, "maps have no [get]"),
        }
    }

    // Elements.

    fn index(&mut self, on: &'a Expr, at: &'a Expr, pos: u32) -> Compiled<Typed> {
        if let ExprKind::Str(name) = &at.kind {
            let op = if self.is_global(on, Global::Doc) {
                Some(Op::Doc(self.document_field(name, at.pos)))
            } else if self.is_global(on, Global::Params) {
                self.param(name)
            } else {
                None
            };
            if let Some(op) = op {
                self.mark(at.pos);
                return Ok(self.typed(op, ty::DEF, pos));
            }
        }
        let value = self.expr(on, None)?;
        self.read_element(value, at, pos)
    }

    fn read_element(&mut self, on: Typed, at: &'a Expr, pos: u32) -> Compiled<Typed> {
        if on.ty.is_def() {
            let at = self.expr(at, None)?;
            let op = Op::IndexDef(at.ty, Box::new((on.node, at.node)));
            return Ok(self.typed(op, ty::DEF, pos));
        }
        if on.ty.dims > 0 || on.ty.class().is_some_and(|c| c.is_a(LIST)) {
            let index = self.value(at, ty::INT, How::Implicit)?;
            let ty = if on.ty.dims > 0 { on.ty.element() } else { ty::DEF };
            self.mark(pos);
            return Ok(self.typed(Op::Index(Box::new((on.node, index))), ty, pos));
        }
        if on.ty.class().is_some_and(|c| c.is_a(MAP)) {
            let key = self.value(at, ty::DEF, How::Boxing)?;
            self.mark(at.pos);
            return self.map_get(on.node, key, pos);
        }
        invalid(pos, format!("Illegal array access on type [{}].", on.ty))
    }
}

/// `list.name`, where only numbers make sense.
pub(super) fn bad_index<T>(name: &str, pos: u32) -> Compiled<T> {
    let mut error =
        match compile_error::<T>(types::ILLEGAL_ARGUMENT, pos, format!("invalid list index [{name}]")) {
            Err(error) => error,
            Ok(value) => return Ok(value),
        };
    error.inner = Some("number_format_exception");
    error.inner_message = Some(format!("For input string: \"{name}\""));
    Err(error)
}

/// Casting nothing, as in `def x = list.clear()`.
pub(super) fn no_value<T>(pos: u32, to: Ty) -> Compiled<T> {
    compile_error(CLASS_CAST, pos, format!("Cannot cast from [void] to [{to}]."))
}
