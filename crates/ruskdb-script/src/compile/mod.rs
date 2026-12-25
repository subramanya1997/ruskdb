//! Turns a parsed script into the form the interpreter runs: finds what each
//! name stands for, checks types and inserts the casts Java would.

use std::collections::HashMap;

use crate::ast::{self, Expr, ExprKind, Source};
use crate::context::{Context, Global, Variable};
use crate::error::{CompileError, Compiled, NOWHERE, compile_error};
use crate::ir::{Function, Node, Op, Program, Uses};
use crate::types::{self, ILLEGAL_ARGUMENT, Ty, ty};

mod assign;
mod block;
mod call;
mod constant;
mod convert;
mod expr;
mod names;
mod operator;
mod scope;

use convert::How;
use scope::Frame;

/// An expression with its static type.
struct Typed {
    node: Node,
    ty: Ty,
    /// Where errors about the expression as a whole are reported.
    pos: u32,
}

/// The signature of one of the script's own functions.
struct Declared {
    index: u32,
    params: Vec<Ty>,
    returns: Ty,
}

struct Compiler<'a> {
    source: &'a Source,
    context: Context,
    own: HashMap<(&'a str, usize), Declared>,
    functions: Vec<Option<Function>>,
    frame: Frame,
    /// The place Java's line table would give for the instruction that comes
    /// next. Errors at run time are reported there.
    line: u32,
    /// Nodes made since the start of the current block.
    nodes: u32,
    level: u32,
    deepest: u32,
    /// Whether all the script does with `params` is read `params.name`.
    params_by_name: bool,
    texts: HashMap<String, u32>,
    program: Parts,
}

/// What ends up in the program, while it grows.
#[derive(Default)]
struct Parts {
    strings: Vec<Box<str>>,
    ready: Vec<crate::ready::Ready>,
    fields: Vec<(Box<str>, u32)>,
    params: Vec<Box<str>>,
    sites: u32,
    statements: Vec<u32>,
    uses: Uses,
}

pub(crate) fn compile(source: &Source, context: Context) -> Compiled<Program> {
    let mut compiler = Compiler {
        source,
        context,
        own: HashMap::new(),
        functions: Vec::new(),
        frame: Frame::new(ty::VOID, false, false),
        line: NOWHERE,
        nodes: 0,
        level: 0,
        deepest: 0,
        params_by_name: reads_params_by_name(source),
        texts: HashMap::new(),
        program: Parts::default(),
    };
    compiler.declare_functions()?;
    for (index, function) in source.functions.iter().enumerate() {
        let compiled = compiler.own_function(function)?;
        compiler.functions[index] = Some(compiled);
    }
    let main = compiler.main()?;
    let Parts { strings, ready, fields, params, sites, mut statements, uses } = compiler.program;
    statements.sort_unstable();
    statements.dedup();
    let functions = compiler.functions.into_iter().flatten().collect();
    let puts_source = uses.source && !compiler.params_by_name;
    let puts_lookups = !compiler.params_by_name;
    Ok(Program {
        context,
        formula: None,
        main,
        functions,
        strings,
        ready,
        fields,
        params,
        sites,
        statements,
        uses,
        puts_source,
        puts_lookups,
    })
}

fn no_statements<T>(name: &str, count: usize, pos: u32) -> Compiled<T> {
    let message = format!(
        "invalid function definition: found no statements for function [{name}] with [{count}] parameters"
    );
    compile_error(ILLEGAL_ARGUMENT, pos, message)
}

/// `params` may then be looked up once instead of for every document.
fn reads_params_by_name(source: &Source) -> bool {
    let mut bare = false;
    let mut visit = |name: &str, by_key: bool| bare |= name == "params" && !by_key;
    names::in_statements(&source.body, &mut visit);
    !bare
}

/// The type of a name. `Metadata` is another class in every context.
fn ty_named(context: Context, name: &str, dims: u8) -> Option<Ty> {
    let named = Ty::named(name, dims)?;
    match named.base {
        types::Base::Class(types::METADATA) => {
            context.metadata().map(|class| Ty { base: types::Base::Class(class), dims })
        }
        _ => Some(named),
    }
}

impl<'a> Compiler<'a> {
    fn declare_functions(&mut self) -> Compiled<()> {
        for function in &self.source.functions {
            let key = (function.name.as_str(), function.params.len());
            let known = |name: &ast::TypeName, role: &str| match ty_named(self.context, &name.name, name.dims)
            {
                Some(ty) => Ok(ty),
                None => {
                    let message = format!(
                        "invalid function definition: {role} type [{}] not found for function [{}/{}]",
                        name.name, key.0, key.1
                    );
                    compile_error(ILLEGAL_ARGUMENT, function.pos, message)
                }
            };
            let returns = known(&function.returns, "return")?;
            let params =
                function.params.iter().map(|(ty, _)| known(ty, "parameter")).collect::<Compiled<_>>()?;
            let index = self.functions.len() as u32;
            if self.own.insert(key, Declared { index, params, returns }).is_some() {
                let message =
                    format!("invalid function definition: found duplicate function [{}/{}].", key.0, key.1);
                return compile_error(ILLEGAL_ARGUMENT, function.pos, message);
            }
            self.functions.push(None);
        }
        Ok(())
    }

    fn own_function(&mut self, function: &'a ast::Function) -> Compiled<Function> {
        let (name, count) = (&function.name, function.params.len());
        if function.body.is_empty() {
            return no_statements(name, count, function.pos);
        }
        let Some(own) = self.own.get(&(name.as_str(), count)) else {
            return compile_error(ILLEGAL_ARGUMENT, function.pos, format!("Unknown call [{name}]"));
        };
        let (returns, types) = (own.returns, own.params.clone());
        self.frame = Frame::new(returns, false, false);
        for ((_, name), ty) in function.params.iter().zip(&types) {
            self.declare(name, *ty, function.pos)?;
        }
        let (body, always_returns) = self.body(&function.body, function.pos)?;
        if !always_returns && !returns.is_void() {
            let message = format!(
                "invalid function definition: not all paths provide a return value for function [{name}] with [{count}] parameters"
            );
            return compile_error(ILLEGAL_ARGUMENT, function.pos, message);
        }
        Ok(self.finish(types, returns, body))
    }

    fn main(&mut self) -> Compiled<Function> {
        if self.source.body.is_empty() {
            return no_statements("execute", self.context.arguments(), 0);
        }
        let returns = self.context.returns();
        self.frame = Frame::new(returns, true, true);
        let (body, _) = self.body(&self.source.body, 0)?;
        Ok(self.finish(Vec::new(), returns, body))
    }

    fn finish(&mut self, params: Vec<Ty>, returns: Ty, body: crate::ir::Block) -> Function {
        // A level of the source becomes up to three nodes: a value, its
        // conversion, and the slot it is kept in.
        let depth = (std::mem::take(&mut self.deepest) + 1) * 3;
        Function { params: params.into(), returns, slots: self.frame.slots, body, depth }
    }

    // Names.

    fn declare(&mut self, name: &str, ty: Ty, pos: u32) -> Compiled<u32> {
        if self.frame.find(name).is_some() || self.variable(name).is_some() {
            return compile_error(ILLEGAL_ARGUMENT, pos, format!("variable [{name}] is already defined"));
        }
        Ok(self.frame.declare(name, ty, true))
    }

    fn variable(&self, name: &str) -> Option<&'static Variable> {
        if !self.frame.sees_context {
            return None;
        }
        self.context.variables().iter().find(|v| v.name == name)
    }

    fn is_variable(&self, name: &str) -> bool {
        self.frame.find(name).is_some() || self.variable(name).is_some()
    }

    /// `a.b.c` as text, if `a` is not a variable: a class, or a mistake.
    fn path(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Name(name) if !self.is_variable(name) => Some(name.clone()),
            ExprKind::Field { on, name, safe: false } => self.path(on).map(|path| format!("{path}.{name}")),
            _ => None,
        }
    }

    fn ty_named(&self, name: &str, dims: u8) -> Option<Ty> {
        ty_named(self.context, name, dims)
    }

    fn class_named(&self, expr: &Expr) -> Option<Ty> {
        self.ty_named(&self.path(expr)?, 0).filter(|ty| ty.class().is_some())
    }

    /// The path if it is neither a class nor something in one.
    fn unknown(&self, expr: &Expr) -> Option<String> {
        let within = match &expr.kind {
            ExprKind::Field { on, .. } => self.class_named(on).is_some(),
            _ => false,
        };
        self.path(expr).filter(|_| !within)
    }

    fn type_named(&self, name: &ast::TypeName, pos: u32) -> Compiled<Ty> {
        match self.ty_named(&name.name, name.dims) {
            Some(ty) => Ok(ty),
            None => compile_error(ILLEGAL_ARGUMENT, pos, format!("Not a type [{}].", name.name)),
        }
    }

    // Making nodes.

    fn mark(&mut self, pos: u32) {
        self.line = pos;
    }

    fn node(&mut self, op: Op) -> Node {
        self.nodes += 1;
        Node { op, line: self.line }
    }

    fn typed(&mut self, op: Op, ty: Ty, pos: u32) -> Typed {
        Typed { node: self.node(op), ty, pos }
    }

    fn text(&mut self, text: &str) -> Op {
        let strings = &mut self.program.strings;
        let at = *self.texts.entry(text.to_string()).or_insert_with(|| {
            strings.push(text.into());
            strings.len() as u32 - 1
        });
        Op::Str(at)
    }

    fn site(&mut self) -> u32 {
        self.program.sites += 1;
        self.program.sites - 1
    }

    fn global(&mut self, global: Global) -> Op {
        match global {
            Global::Score => {
                self.program.uses.score = true;
                return Op::Score;
            }
            Global::Doc => self.program.uses.doc = true,
            Global::TermStats => self.program.uses.term_stats = true,
            // Its `_source` may be asked for in ways that cannot be seen here.
            Global::Params => {
                self.program.uses.source |=
                    !self.params_by_name && self.source.names_source && !self.context.lookups().is_empty();
            }
            _ => {}
        }
        Op::Global(global)
    }
}

/// Finds or adds a name in a list, and gives its place.
fn place_of(names: &mut Vec<Box<str>>, name: &str) -> u32 {
    let at = names.iter().position(|n| **n == *name).unwrap_or_else(|| {
        names.push(name.into());
        names.len() - 1
    });
    at as u32
}

fn invalid<T>(pos: u32, message: impl Into<String>) -> Compiled<T> {
    compile_error(ILLEGAL_ARGUMENT, pos, message)
}

/// An error Elasticsearch reports without a place.
fn unplaced<T>(class: crate::types::ClassId, message: Option<&str>) -> Compiled<T> {
    Err(Box::new(CompileError {
        class,
        message: message.map(str::to_string),
        pos: None,
        inner: None,
        inner_message: None,
    }))
}
