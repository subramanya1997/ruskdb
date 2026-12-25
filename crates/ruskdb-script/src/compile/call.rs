//! Calls, lambdas and references to methods.

use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_extract::{Dissect, Grok, Naming};

use crate::api::{self, Code, Method};
use crate::ast::{Expr, Stmt, StmtKind, TypeName};
use crate::error::{Compiled, NOWHERE};
use crate::ir::{Node, Op};
use crate::ready::{Extractor, Ready};
use crate::types::{self, ClassId, Ty, ty};

use super::scope::Frame;
use super::{Compiler, How, Typed, invalid};

impl<'a> Compiler<'a> {
    pub fn arguments(&mut self, args: &'a [Expr], params: &[Ty]) -> Compiled<Box<[Node]>> {
        args.iter().zip(params).map(|(arg, ty)| self.value(arg, *ty, How::Boxing)).collect()
    }

    /// A function of the script or its context.
    pub fn call(&mut self, name: &'a str, args: &'a [Expr], pos: u32) -> Compiled<Typed> {
        if name == "$" {
            return self.field_or(args, pos);
        }
        if let Some(own) = self.own.get(&(name, args.len())) {
            let (index, params, returns) = (own.index, own.params.clone(), own.returns);
            self.mark(pos);
            let nodes = args
                .iter()
                .zip(&params)
                .map(|(arg, ty)| self.value(arg, *ty, How::Implicit))
                .collect::<Compiled<_>>()?;
            return Ok(self.typed(Op::Function(index, nodes), returns, pos));
        }
        let known = if self.frame.sees_context { self.context.functions() } else { &[] };
        let Some(method) = known.iter().find_map(|class| api::static_method(*class, name, args.len())) else {
            return invalid(pos, format!("Unknown call [{name}] with [{}] arguments.", args.len()));
        };
        self.program.uses.doc |= method.class == types::DOC_FUNCTIONS;
        self.mark(pos);
        let Code::Bound { fixed, .. } = method.code else {
            let nodes = self.arguments(args, &method.params)?;
            if method.class == types::GROK_FUNCTIONS {
                return self.extractor(name, &nodes, pos);
            }
            return Ok(self.typed(Op::Call(method, nodes), method.returns, pos));
        };
        // The first arguments are done with before the others are looked at.
        let first = self.arguments(&args[..fixed], &method.params)?;
        let made_at = self.line;
        let rest = self.arguments(&args[fixed..], &method.params[fixed..])?;
        let site = self.site();
        let op = Op::Bound { method, fixed: first, made_at, args: rest, site };
        Ok(self.typed(op, method.returns, pos))
    }

    /// `$('name', other)` is `field('name').get(other)`.
    fn field_or(&mut self, args: &'a [Expr], pos: u32) -> Compiled<Typed> {
        let [name, other] = args else {
            return super::unplaced(
                types::ILLEGAL_ARGUMENT,
                Some(
                    "invalid number of arguments for [$] shortcut for [field]; \
                     expected <field name> and <default value>",
                ),
            );
        };
        let field = self.call("field", std::slice::from_ref(name), pos)?;
        let other = self.value(other, ty::DEF, How::Implicit)?;
        self.mark(pos);
        let site = self.site();
        let args = Box::new([field.node, other]);
        Ok(self.typed(Op::CallDef { name: "get".into(), args, site }, ty::DEF, pos))
    }

    /// `grok` and `dissect` read their patterns while the script is compiled.
    fn extractor(&mut self, name: &str, args: &[Node], pos: u32) -> Compiled<Typed> {
        let mut texts = Vec::new();
        for (at, arg) in args.iter().enumerate() {
            let Op::Str(text) = arg.op else {
                let message =
                    format!("all arguments to [{name}] must be constant but the [{}] argument isn't", at + 1);
                return invalid(pos, message);
            };
            texts.push(self.program.strings[text as usize].clone());
        }
        let (inner, made) = if name == "grok" {
            let grok = Grok::new(&[&texts[0]], &BTreeMap::new(), Naming::Legacy)
                .and_then(|grok| match grok.warnings() {
                    [] => Ok(grok),
                    warnings => Err(format!("emitted warnings: [{}]", warnings.join(", "))),
                })
                .map_err(|why| format!("error compiling grok pattern [{}]: {why}", texts[0]));
            ("illegal_argument_exception", grok.map(|grok| Extractor::Grok(Arc::new(grok))))
        } else {
            let separator = texts.get(1).map_or("", |text| text);
            (
                "pattern_parse_exception",
                Dissect::new(&texts[0], separator)
                    .map(|dissect| Extractor::Dissect(Arc::new(dissect)))
                    .map_err(|malformed| malformed.reason),
            )
        };
        match made {
            Ok(extractor) => Ok(self.ready(Ready::Extractor(extractor), types::GROUP_EXTRACTOR, pos)),
            Err(why) => invalid(pos, format!("error invoking [{name}] at compile time"))
                .map_err(|error| error.because(inner, why)),
        }
    }

    pub fn method(
        &mut self,
        on: &'a Expr,
        name: &'a str,
        args: &'a [Expr],
        safe: bool,
        pos: u32,
    ) -> Compiled<Typed> {
        if let Some(class) = self.class_named(on) {
            let found = class.class().and_then(|id| api::static_method(id, name, args.len()));
            let Some(method) = found else {
                return invalid(pos, format!("static method [{class}, {name}/{}] not found", args.len()));
            };
            self.mark(pos);
            let nodes = self.arguments(args, &method.params)?;
            return Ok(self.static_call(method, nodes, pos));
        }
        if let Some(path) = self.unknown(on) {
            return invalid(pos, format!("cannot resolve symbol [{path}]"));
        }
        if args.is_empty()
            && matches!(name, "size" | "isEmpty")
            && let Some(field) = self.doc_field(on)
        {
            self.mark(pos);
            let op = if name == "size" { Op::DocSize(field) } else { Op::DocEmpty(field) };
            return Ok(self.typed(op, ty::DEF, pos));
        }
        let value = self.expr(on, None)?;
        if !safe {
            return self.call_on(value.node, value.ty, name, args, pos);
        }
        self.null_safe(value, |c, node, ty| c.call_on(node, ty, name, args, pos))
    }

    fn static_call(&mut self, method: &'static Method, nodes: Box<[Node]>, pos: u32) -> Typed {
        let mut nodes = nodes.into_vec();
        let op = match (method.code, nodes.len()) {
            (Code::F1(code), 1) => Op::F1(code, Box::new(nodes.remove(0))),
            (Code::F2(code), 2) => {
                let second = nodes.remove(1);
                Op::F2(code, Box::new((nodes.remove(0), second)))
            }
            _ => Op::Call(method, nodes.into()),
        };
        self.typed(op, method.returns, pos)
    }

    fn call_on(&mut self, on: Node, ty: Ty, name: &str, args: &'a [Expr], pos: u32) -> Compiled<Typed> {
        self.mark(pos);
        let mut nodes = vec![on];
        if ty.is_def() || is_field_method(ty, name, args.len()) {
            for arg in args {
                let value = self.expr(arg, None)?;
                if value.ty.is_void() {
                    return super::expr::no_value(arg.pos, ty::DEF);
                }
                nodes.push(value.node);
            }
            let site = self.site();
            return Ok(self.typed(Op::CallDef { name: name.into(), args: nodes.into(), site }, ty::DEF, pos));
        }
        if ty.is_void() {
            return super::expr::no_value(pos, ty::DEF);
        }
        let method = ty.boxed().class().and_then(|class| api::method(class, name, args.len()));
        let Some(method) = method else {
            return invalid(pos, format!("member method [{ty}, {name}/{}] not found", args.len()));
        };
        nodes.extend(self.arguments(args, &method.params)?);
        Ok(self.typed(Op::Call(method, nodes.into()), method.returns, pos))
    }

    // Functions as values.

    /// The interface a lambda is wanted as, with its method. Without one the
    /// lambda takes and returns `def`.
    fn interface(&self, wanted: Option<Ty>, pos: u32) -> Compiled<Option<(ClassId, &'static Method)>> {
        let Some(ty) = wanted.filter(|ty| !ty.is_def()) else { return Ok(None) };
        match ty.class().and_then(|id| api::single_method(id).map(|method| (id, method))) {
            Some(found) => Ok(Some(found)),
            None => {
                let message = format!("Cannot pass lambda to [{ty}], not a functional interface");
                invalid(pos, message)
            }
        }
    }

    pub fn lambda(
        &mut self,
        params: &'a [(Option<TypeName>, String)],
        body: &'a [Stmt],
        expression: bool,
        pos: u32,
        wanted: Option<Ty>,
    ) -> Compiled<Typed> {
        let interface = self.interface(wanted, pos)?;
        if let Some((id, method)) = interface
            && method.params.len() != params.len()
        {
            let message =
                format!("Incorrect number of parameters for [{}] in [{}]", method.name, ty::class(id));
            return super::unplaced(types::ILLEGAL_ARGUMENT, Some(&message));
        }
        if let Some((_, name)) = params.iter().find(|(_, name)| self.frame.find(name).is_some()) {
            return invalid(pos, format!("variable [{name}] is already defined"));
        }
        let captured = self.captured(params, body);
        let mut types: Vec<Ty> = captured.iter().map(|(_, local)| local.ty).collect();
        // Whoever wants nothing back does not mind being given something.
        let wants = interface.map_or(ty::VOID, |(_, method)| method.returns);
        let returns = if wants.is_void() { ty::DEF } else { open(wants) };
        let mut frame = Frame::new(returns, self.frame.sees_context, false);
        for (name, local) in &captured {
            frame.declare(name, local.ty, false);
        }
        let outer =
            (std::mem::replace(&mut self.frame, frame), self.line, self.level, self.deepest, self.nodes);
        (self.line, self.level, self.deepest) = (NOWHERE, 0, 0);
        for (at, (declared, name)) in params.iter().enumerate() {
            let ty = match (declared, interface) {
                (Some(name), _) => self.type_named(name, pos)?,
                (None, Some((_, method))) => open(method.params[at]),
                (None, None) => ty::DEF,
            };
            self.declare(name, ty, pos)?;
            types.push(ty);
        }
        let block = self.lambda_body(body, expression, wants, pos)?;
        let function = self.finish(types, returns, block);
        (self.frame, self.line, self.level, self.deepest, self.nodes) = outer;
        self.functions.push(Some(function));
        let op = Op::Lambda {
            function: self.functions.len() as u32 - 1,
            captured: captured.iter().map(|(_, local)| local.slot).collect(),
            interface: interface.map(|(id, _)| id),
        };
        self.mark(pos);
        Ok(self.typed(op, wanted.unwrap_or(ty::DEF), pos))
    }

    /// The variables around a lambda that it uses, in the order it does.
    fn captured(
        &self,
        params: &[(Option<TypeName>, String)],
        body: &'a [Stmt],
    ) -> Vec<(&'a str, super::scope::Local)> {
        let mut found: Vec<(&str, super::scope::Local)> = Vec::new();
        super::names::in_statements(body, &mut |name, _| {
            let known = found.iter().any(|(n, _)| *n == name) || params.iter().any(|(_, p)| p == name);
            if let (false, Some(local)) = (known, self.frame.find(name)) {
                found.push((name, local));
            }
        });
        found
    }

    fn lambda_body(
        &mut self,
        body: &'a [Stmt],
        expression: bool,
        wants: Ty,
        pos: u32,
    ) -> Compiled<crate::ir::Block> {
        if let (true, [Stmt { kind: StmtKind::Expr(value), .. }]) = (expression, body) {
            return self.expression_body(value, pos);
        }
        if body.is_empty() {
            return super::unplaced(types::NULL_POINTER, None);
        }
        let (block, always_returns) = self.body(body, pos)?;
        if !always_returns && !wants.is_void() {
            return invalid(pos, "not all paths return a value for lambda");
        }
        Ok(block)
    }

    /// `Type::method`, `Type::new`, `variable::method` or `this::function`.
    pub fn reference(
        &mut self,
        on: &'a TypeName,
        name: &'a str,
        pos: u32,
        wanted: Option<Ty>,
    ) -> Compiled<Typed> {
        let interface = self.interface(wanted, pos)?;
        let id = interface.map(|(id, _)| id);
        let count = interface.map(|(_, method)| method.params.len());
        let ty = wanted.unwrap_or(ty::DEF);
        if on.name == "this" {
            return self.own_reference(name, interface, pos, ty);
        }
        if let Some(local) = self.frame.find(&on.name).filter(|_| on.dims == 0) {
            if let (Some(class), Some(count)) = (local.ty.boxed().class(), count)
                && api::method(class, name, count).is_none()
            {
                return invalid(pos, missing_reference(&on.name, name, count, interface));
            }
            let op_on = Box::new(self.node(Op::Local(local.slot)));
            self.mark(pos);
            return Ok(self.typed(Op::BoundRef { name: name.into(), on: op_on, interface: id }, ty, pos));
        }
        let Some(target) = self.ty_named(&on.name, on.dims) else {
            return invalid(pos, format!("variable [{}] is not defined", on.name));
        };
        self.mark(pos);
        if target.dims > 0 {
            return Ok(self.typed(Op::ArrayRef(target.element(), id), ty, pos));
        }
        let Some(class) = target.class() else {
            return invalid(pos, format!("variable [{}] is not defined", on.name));
        };
        let name = if name == "new" { api::NEW } else { name };
        if let Some(count) = count
            && api::referred(class, name, count).is_none()
        {
            return invalid(pos, missing_reference(&on.name, name, count, interface));
        }
        Ok(self.typed(Op::MethodRef { class, name: name.into(), interface: id }, ty, pos))
    }

    fn own_reference(
        &mut self,
        name: &'a str,
        target: Option<(ClassId, &'static Method)>,
        pos: u32,
        ty: Ty,
    ) -> Compiled<Typed> {
        let count = target.map(|(_, method)| method.params.len());
        // Without an interface the number of arguments is not known; the
        // only function of that name is then meant.
        let mut own = self.own.iter().filter(|((n, args), _)| *n == name && count.is_none_or(|c| c == *args));
        let Some((_, function)) = own.next() else {
            return invalid(pos, missing_reference("this", name, count.unwrap_or(0), target));
        };
        let op = Op::Lambda {
            function: function.index,
            captured: Box::new([]),
            interface: target.map(|(id, _)| id),
        };
        self.mark(pos);
        Ok(self.typed(op, ty, pos))
    }
}

fn missing_reference(on: &str, name: &str, count: usize, interface: Option<(ClassId, &Method)>) -> String {
    let (class, method) =
        interface.map_or(("def".to_string(), ""), |(id, m)| (ty::class(id).to_string(), m.name));
    format!("function reference [{on}::{name}/{count}] matching [{class}, {method}/{count}] not found")
}

/// Lambdas see what their interface calls `Object` as `def`.
fn open(ty: Ty) -> Ty {
    if ty == ty::OBJECT { ty::DEF } else { ty }
}

/// What `field('name')` gives is only known to be a field, but methods of all
/// kinds of fields can be called on it.
fn is_field_method(ty: Ty, name: &str, args: usize) -> bool {
    ty == ty::class(types::FIELD)
        && api::method(types::FIELD, name, args).is_none()
        && ClassId::all().any(|kind| kind.is_a(types::FIELD) && api::method(kind, name, args).is_some())
}
