//! Statements, and whether what follows them can be reached.

use crate::ast::{Catch, Expr, ExprKind, Stmt, StmtKind, TypeName};
use crate::error::{Compiled, compile_error};
use crate::ir::{Block, Node, Op, Prim, St};
use crate::types::{self, CLASS_CAST, ITERABLE, ty};

use super::{Compiler, How, Typed, invalid};

/// How control leaves a statement.
#[derive(Clone, Copy, Default)]
struct Exits {
    /// Always by `return` or `throw`.
    method: bool,
    /// Always out of the innermost loop, by those or `break`.
    enclosing_loop: bool,
    /// Never to the next statement.
    all: bool,
    any_break: bool,
    any_continue: bool,
}

impl Exits {
    const METHOD: Exits =
        Exits { method: true, enclosing_loop: true, all: true, any_break: false, any_continue: false };

    /// One of two ways is taken.
    fn either(self, other: Exits) -> Exits {
        Exits {
            method: self.method && other.method,
            enclosing_loop: self.enclosing_loop && other.enclosing_loop,
            all: self.all && other.all,
            any_break: self.any_break || other.any_break,
            any_continue: self.any_continue || other.any_continue,
        }
    }

    /// The way may also not be taken at all.
    fn maybe(self) -> Exits {
        self.either(Exits::default())
    }
}

/// Where a statement is.
#[derive(Clone, Copy)]
struct Place {
    in_loop: bool,
    /// Nothing follows it in the function, so an expression is its result.
    last: bool,
    last_in_loop: bool,
}

impl<'a> Compiler<'a> {
    /// The statements of a function or script, and whether they always return.
    pub fn body(&mut self, statements: &'a [Stmt], pos: u32) -> Compiled<(Block, bool)> {
        let place = Place { in_loop: false, last: true, last_in_loop: false };
        let (block, exits) = self.block(statements, pos, place)?;
        Ok((block, exits.method))
    }

    fn block(&mut self, statements: &'a [Stmt], pos: u32, place: Place) -> Compiled<(Block, Exits)> {
        let scope = self.frame.enter();
        self.level += 1;
        self.deepest = self.deepest.max(self.level);
        let before = std::mem::take(&mut self.nodes);
        let mut done = Vec::with_capacity(statements.len());
        let mut exits = Exits::default();
        for (at, statement) in statements.iter().enumerate() {
            if exits.all {
                return invalid(pos, "invalid block: unreachable statement");
            }
            let end = at + 1 == statements.len();
            let place = Place { last: place.last && end, last_in_loop: place.last_in_loop && end, ..place };
            let next = self.statement(statement, place, &mut done)?;
            exits = Exits {
                method: next.method,
                enclosing_loop: next.enclosing_loop,
                all: next.all,
                any_break: exits.any_break || next.any_break,
                any_continue: exits.any_continue || next.any_continue,
            };
        }
        let cost = std::mem::replace(&mut self.nodes, before) + done.len() as u32;
        self.level -= 1;
        self.frame.leave(scope);
        Ok((Block { statements: done.into(), cost }, exits))
    }

    /// The body of `x -> value`.
    pub fn expression_body(&mut self, value: &'a Expr, pos: u32) -> Compiled<Block> {
        let before = std::mem::take(&mut self.nodes);
        self.program.statements.push(pos);
        let mut done = Vec::new();
        let returns = self.frame.returns;
        let typed = self.expr_as(value, Some(returns), How::Boxing)?;
        self.give_back(typed, &mut done)?;
        let cost = std::mem::replace(&mut self.nodes, before) + 1;
        Ok(Block { statements: done.into(), cost })
    }

    fn statement(&mut self, statement: &'a Stmt, place: Place, out: &mut Vec<St>) -> Compiled<Exits> {
        let pos = statement.pos;
        if !matches!(statement.kind, StmtKind::Declare { .. }) {
            self.program.statements.push(pos);
        }
        match &statement.kind {
            StmtKind::Expr(value) => self.expression_statement(value, place, out),
            StmtKind::Declare { ty, vars } => {
                for var in vars {
                    self.program.statements.push(var.pos);
                    let Some(ty) = self.ty_named(&ty.name, ty.dims) else {
                        return invalid(
                            var.pos,
                            format!("invalid declaration: cannot resolve type [{}]", ty.name),
                        );
                    };
                    let value = var.value.as_ref().map(|v| self.value(v, ty, How::Implicit)).transpose()?;
                    let slot = self.declare(&var.name, ty, var.pos)?;
                    out.push(St::Declare(slot, value, ty));
                }
                Ok(Exits::default())
            }
            StmtKind::Return(None) => {
                let returns = self.frame.returns;
                if !returns.is_void() {
                    let own = if self.frame.is_main { ty::DEF } else { returns };
                    return compile_error(CLASS_CAST, pos, format!("cannot cast from [{own}] to [void]"));
                }
                out.push(St::Return(None));
                Ok(Exits::METHOD)
            }
            StmtKind::Return(Some(value)) => {
                let node = self.value(value, self.frame.returns, How::Boxing)?;
                out.push(St::Return(Some(node)));
                Ok(Exits::METHOD)
            }
            StmtKind::Throw(value) => {
                let node = self.value(value, ty::class(types::EXCEPTION), How::Implicit)?;
                out.push(St::Throw(node));
                Ok(Exits::METHOD)
            }
            StmtKind::Break => {
                if !place.in_loop {
                    return invalid(pos, "invalid break statement: not inside loop");
                }
                out.push(St::Break);
                Ok(Exits { enclosing_loop: true, all: true, any_break: true, ..Exits::default() })
            }
            StmtKind::Continue => {
                if !place.in_loop {
                    return invalid(pos, "invalid continue statement: not inside loop");
                }
                if place.last_in_loop {
                    return invalid(pos, "extraneous continue statement");
                }
                out.push(St::Continue);
                Ok(Exits { all: true, any_continue: true, ..Exits::default() })
            }
            StmtKind::If { cond, then, other } => {
                self.if_statement(cond, then, other.as_deref(), pos, place, out)
            }
            StmtKind::While { cond, body, body_first } => {
                let scope = self.frame.enter();
                let exits = match body_first {
                    true => self.do_loop(cond, body.as_deref().unwrap_or_default(), pos, out),
                    false => {
                        let head = Head { name: "while", init: None, cond: Some(cond), after: None };
                        self.head_loop(head, body.as_deref(), pos, out)
                    }
                };
                self.frame.leave(scope);
                exits
            }
            StmtKind::For { init, cond, after, body } => {
                let scope = self.frame.enter();
                let head =
                    Head { name: "for", init: init.as_deref(), cond: cond.as_ref(), after: after.as_ref() };
                let exits = self.head_loop(head, body.as_deref(), pos, out);
                self.frame.leave(scope);
                exits
            }
            StmtKind::ForEach { ty, name, over, body } => self.for_each(ty, name, over, body, pos, out),
            StmtKind::Try { body, catches } => self.try_statement(body, catches, pos, place, out),
        }
    }

    fn expression_statement(&mut self, value: &'a Expr, place: Place, out: &mut Vec<St>) -> Compiled<Exits> {
        let returns = self.frame.returns;
        if !place.last || returns.is_void() {
            out.push(St::Expr(self.effect(value)?));
            return Ok(Exits::default());
        }
        // Unlike after `return`, the expression does not know what is wanted.
        let typed = self.expr(value, None)?;
        self.give_back(typed, out)
    }

    /// Returns a value, unless there is none.
    fn give_back(&mut self, typed: Typed, out: &mut Vec<St>) -> Compiled<Exits> {
        if typed.ty.is_void() {
            out.push(St::Expr(typed.node));
            return Ok(Exits::default());
        }
        let node = self.convert(typed, self.frame.returns, How::Boxing)?;
        out.push(St::Return(Some(node)));
        Ok(Exits::METHOD)
    }

    /// An expression whose value nobody reads, which only makes sense if it
    /// also does something.
    fn effect(&mut self, value: &'a Expr) -> Compiled<Node> {
        if let ExprKind::Name(_) = &value.kind {
            // Whether there is one comes first.
            self.expr(value, None)?;
        }
        let what = super::assign::describe(&value.kind);
        let problem = match &value.kind {
            ExprKind::Assign(..)
            | ExprKind::Step { .. }
            | ExprKind::Call(..)
            | ExprKind::Method { .. }
            | ExprKind::New(..) => return Ok(self.expr(value, None)?.node),
            ExprKind::Null
            | ExprKind::Bool(_)
            | ExprKind::Int { .. }
            | ExprKind::Decimal { .. }
            | ExprKind::Str(_)
            | ExprKind::Regex { .. }
            | ExprKind::Name(_) => format!("{what} not used"),
            ExprKind::Field { .. } | ExprKind::Index(..) => format!("result of {what} not used"),
            _ => format!("result not used from {what}"),
        };
        invalid(value.pos, format!("not a statement: {problem}"))
    }

    fn if_statement(
        &mut self,
        cond: &'a Expr,
        then: &'a [Stmt],
        other: Option<&'a [Stmt]>,
        pos: u32,
        place: Place,
        out: &mut Vec<St>,
    ) -> Compiled<Exits> {
        let cond = self.value(cond, ty::BOOL, How::Implicit)?;
        if matches!(cond.op, Op::Prim(_)) {
            return invalid(pos, "extraneous if block");
        }
        if then.is_empty() {
            return invalid(pos, "extraneous if block");
        }
        let (block, exits) = self.block(then, then[0].pos, place)?;
        let Some(other) = other else {
            out.push(St::If(cond, block, None));
            return Ok(exits.maybe());
        };
        if other.is_empty() {
            return invalid(pos, "extraneous else block.");
        }
        let (other, other_exits) = self.block(other, other[0].pos, place)?;
        out.push(St::If(cond, block, Some(other)));
        Ok(exits.either(other_exits))
    }

    fn head_loop(
        &mut self,
        head: Head<'a>,
        body: Option<&'a [Stmt]>,
        pos: u32,
        out: &mut Vec<St>,
    ) -> Compiled<Exits> {
        let mut init = Vec::new();
        if let Some(first) = head.init {
            match &first.kind {
                StmtKind::Expr(value) => init.push(St::Expr(self.effect(value)?)),
                _ => {
                    let place = Place { in_loop: false, last: false, last_in_loop: false };
                    self.statement(first, place, &mut init)?;
                }
            }
        }
        let cond = head.cond.map(|c| self.value(c, ty::BOOL, How::Implicit)).transpose()?;
        let constant = match cond.as_ref().map(|c| &c.op) {
            None => Some(true),
            Some(Op::Prim(Prim::Bool(value))) => Some(*value),
            _ => None,
        };
        let name = head.name;
        if constant == Some(false) {
            return invalid(pos, format!("extraneous {name} loop"));
        }
        let forever = constant == Some(true);
        self.mark(pos);
        let (body, exits) = self.loop_block(body.unwrap_or_default(), pos)?;
        if exits.enclosing_loop && !exits.any_continue {
            return invalid(pos, format!("extraneous {name} loop"));
        }
        if forever && !exits.method && !exits.any_break && body.statements.is_empty() {
            return invalid(pos, format!("no paths escape from {name} loop"));
        }
        let after = head.after.map(|a| self.effect(a)).transpose()?;
        // Several variables declared at once are several statements.
        let last = init.pop();
        out.extend(init);
        out.push(St::Loop { init: last.map(Box::new), cond, after, body, body_first: false, line: pos });
        Ok(self.after_loop(forever && !exits.any_break))
    }

    fn after_loop(&self, never_ends: bool) -> Exits {
        if never_ends { Exits::METHOD } else { Exits::default() }
    }

    fn do_loop(&mut self, cond: &'a Expr, body: &'a [Stmt], pos: u32, out: &mut Vec<St>) -> Compiled<Exits> {
        if body.is_empty() {
            return invalid(pos, "extraneous do-while loop");
        }
        self.mark(pos);
        let (body, exits) = self.loop_block(body, pos)?;
        if exits.enclosing_loop && !exits.any_continue {
            return invalid(pos, "extraneous do-while loop");
        }
        let cond = self.value(cond, ty::BOOL, How::Implicit)?;
        let forever = match &cond.op {
            Op::Prim(Prim::Bool(false)) => return invalid(pos, "extraneous do-while loop"),
            Op::Prim(_) => true,
            _ => false,
        };
        out.push(St::Loop { init: None, cond: Some(cond), after: None, body, body_first: true, line: pos });
        Ok(self.after_loop(forever && !exits.any_break))
    }

    fn loop_block(&mut self, body: &'a [Stmt], pos: u32) -> Compiled<(Block, Exits)> {
        self.block(body, pos, Place { in_loop: true, last: false, last_in_loop: true })
    }

    fn for_each(
        &mut self,
        ty: &TypeName,
        name: &'a str,
        over: &'a Expr,
        body: &'a [Stmt],
        pos: u32,
        out: &mut Vec<St>,
    ) -> Compiled<Exits> {
        let scope = self.frame.enter();
        let over = self.expr(over, None)?;
        let from = self.line;
        let Some(ty) = self.ty_named(&ty.name, ty.dims) else {
            return invalid(pos, format!("invalid foreach loop: cannot resolve type [{}].", ty.name));
        };
        let slot = self.declare(name, ty, pos)?;
        self.frame.freeze();
        if body.is_empty() {
            return invalid(pos, "extraneous foreach loop");
        }
        self.mark(pos);
        let (body, exits) = self.loop_block(body, pos)?;
        if exits.enclosing_loop && !exits.any_continue {
            return invalid(pos, "extraneous foreach loop");
        }
        self.frame.leave(scope);
        if over.ty.dims > 0 {
            let element = Typed { node: Node { op: Op::Null, line: pos }, ty: over.ty.element(), pos };
            self.convert(element, ty, How::Explicit)?;
        } else if !(over.ty.is_def() || over.ty.is_a(ty::class(ITERABLE))) {
            let message = format!("invalid foreach loop: cannot iterate over type [{}].", over.ty);
            return invalid(pos, message);
        }
        let over = Node { op: over.node.op, line: from };
        out.push(St::ForEach { slot, over, cast: ty, body, line: pos });
        Ok(Exits::default())
    }

    fn try_statement(
        &mut self,
        body: &'a [Stmt],
        catches: &'a [Catch],
        pos: u32,
        place: Place,
        out: &mut Vec<St>,
    ) -> Compiled<Exits> {
        if body.is_empty() {
            return invalid(pos, "extraneous try statement");
        }
        let (block, mut exits) = self.block(body, pos, place)?;
        let mut handlers = Vec::with_capacity(catches.len());
        for catch in catches {
            let Some(class) = self.ty_named(&catch.class.name, catch.class.dims) else {
                let message =
                    format!("invalid catch declaration: cannot resolve type [{}]", catch.class.name);
                return invalid(catch.pos, message);
            };
            let id = class.class().filter(|_| super::convert::is_exception(class));
            let Some(id) = id else {
                let message = format!("cannot cast from [{class}] to [java.lang.Exception]");
                return compile_error(CLASS_CAST, catch.pos, message);
            };
            self.program.statements.push(catch.pos);
            let scope = self.frame.enter();
            let slot = self.declare(&catch.name, class, catch.pos)?;
            let (handler, caught) = self.block(&catch.body, catch.pos, place)?;
            self.frame.leave(scope);
            exits = exits.either(caught);
            handlers.push((id, slot, handler));
        }
        out.push(St::Try(block, handlers.into()));
        Ok(exits)
    }
}

/// What a `for` or `while` begins with.
struct Head<'a> {
    name: &'static str,
    init: Option<&'a Stmt>,
    cond: Option<&'a Expr>,
    after: Option<&'a Expr>,
}
