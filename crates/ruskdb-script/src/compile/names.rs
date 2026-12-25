//! Finds the names a lambda uses, to know what it has to capture.

use crate::ast::{Expr, ExprKind, Stmt, StmtKind};

/// Told of a name, and whether it is only used to read `name.key`.
type Visit<'v, 'a> = &'v mut dyn FnMut(&'a str, bool);

/// Calls `visit` for every name in some statements, nested lambdas included.
pub(super) fn in_statements<'a>(body: &'a [Stmt], visit: Visit<'_, 'a>) {
    for statement in body {
        match &statement.kind {
            StmtKind::If { cond, then, other } => {
                in_expression(cond, visit);
                in_statements(then, visit);
                in_statements(other.as_deref().unwrap_or_default(), visit);
            }
            StmtKind::While { cond, body, .. } => {
                in_expression(cond, visit);
                in_statements(body.as_deref().unwrap_or_default(), visit);
            }
            StmtKind::For { init, cond, after, body } => {
                in_statements(init.as_deref().map(std::slice::from_ref).unwrap_or_default(), visit);
                cond.iter().chain(after).for_each(|e| in_expression(e, visit));
                in_statements(body.as_deref().unwrap_or_default(), visit);
            }
            StmtKind::ForEach { over, body, .. } => {
                in_expression(over, visit);
                in_statements(body, visit);
            }
            StmtKind::Try { body, catches } => {
                in_statements(body, visit);
                catches.iter().for_each(|c| in_statements(&c.body, visit));
            }
            StmtKind::Declare { vars, .. } => {
                vars.iter().filter_map(|v| v.value.as_ref()).for_each(|e| in_expression(e, visit));
            }
            StmtKind::Return(value) => value.iter().for_each(|e| in_expression(e, visit)),
            StmtKind::Throw(value) | StmtKind::Expr(value) => in_expression(value, visit),
            StmtKind::Break | StmtKind::Continue => {}
        }
    }
}

/// `name` in `name.key` or `name['key']`.
fn holder(expr: &Expr) -> Option<&str> {
    let on = match &expr.kind {
        ExprKind::Field { on, .. } => on,
        ExprKind::Index(on, at) if matches!(at.kind, ExprKind::Str(_)) => on,
        _ => return None,
    };
    match &on.kind {
        ExprKind::Name(name) => Some(name),
        _ => None,
    }
}

fn in_expression<'a>(expr: &'a Expr, visit: Visit<'_, 'a>) {
    if let Some(name) = holder(expr) {
        return visit(name, true);
    }
    let mut all = |list: &'a [Expr]| list.iter().for_each(|e| in_expression(e, visit));
    match &expr.kind {
        ExprKind::Name(name) => visit(name, false),
        // `name::method` may be a reference to a method of a variable.
        ExprKind::FuncRef { on, .. } => visit(&on.name, false),
        ExprKind::Binary(_, a, b)
        | ExprKind::Compare(_, a, b)
        | ExprKind::Logic(_, a, b)
        | ExprKind::Elvis(a, b)
        | ExprKind::Index(a, b) => {
            in_expression(a, visit);
            in_expression(b, visit);
        }
        ExprKind::Cond(a, b, c) => [a, b, c].into_iter().for_each(|e| in_expression(e, visit)),
        ExprKind::InstanceOf(e, _) | ExprKind::Unary(_, e) | ExprKind::Cast(_, e) => in_expression(e, visit),
        ExprKind::Assign(_, target, value) => {
            in_target(target, visit);
            in_expression(value, visit);
        }
        ExprKind::Step { target, .. } => in_target(target, visit),
        ExprKind::Field { on, .. } => in_expression(on, visit),
        ExprKind::List(items)
        | ExprKind::New(_, items)
        | ExprKind::NewArray(_, items)
        | ExprKind::ArrayOf(_, items)
        | ExprKind::Call(_, items) => all(items),
        ExprKind::Map(entries) => entries.iter().for_each(|(k, v)| {
            in_expression(k, visit);
            in_expression(v, visit);
        }),
        ExprKind::Method { on, args, .. } => {
            all(args);
            in_expression(on, visit);
        }
        ExprKind::Lambda { body, .. } => in_statements(body, visit),
        ExprKind::Null
        | ExprKind::Bool(_)
        | ExprKind::Int { .. }
        | ExprKind::Decimal { .. }
        | ExprKind::Str(_)
        | ExprKind::Regex { .. } => {}
    }
}

fn in_target<'a>(target: &'a Expr, visit: Visit<'_, 'a>) {
    in_expression(target, visit);
    if let Some(name) = holder(target) {
        visit(name, false);
    }
}
