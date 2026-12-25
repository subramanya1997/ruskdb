//! Runs compiled scripts.
//!
//! Expressions are evaluated by walking their tree. Where the compiler knew
//! that a number is wanted, `double`, `long`, `int` and `truth` go down the
//! tree without wrapping what they pass up, which is what scoring scripts
//! spend their time on.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::api::{self, Bound, Code, Method};
use crate::context::Globals;
use crate::docs::Docs;
use crate::error::{Exception, Result, Thrown, class_cast, illegal_argument, null_pointer, throw};
use crate::function::Lambda;
use crate::ir::{Block, Function, Node, Op, Program, St, Two};
use crate::meter;
use crate::ops::{self, Num};
use crate::text::Out;
use crate::types::{self, Base, ClassId, LIST, MAP, OBJECT, Ty, ty};
use crate::value::{List, ListKind, Object, Value};
use crate::walk::Walk;

pub(crate) struct Vm {
    /// Cloned for every call of a lambda, by a count that no other thread
    /// touches.
    #[allow(clippy::redundant_allocation)]
    pub program: Rc<Arc<Program>>,
    stack: Vec<Value>,
    base: usize,
    strings: Rc<[Value]>,
    ready: Rc<[Value]>,
    /// What each place that looks methods up found last, by class.
    sites: Vec<(ClassId, Option<&'static Method>)>,
    pub globals: Globals,
    pub docs: Docs,
    /// Functions that were made ready with their first arguments.
    bound: Vec<Option<Rc<dyn Bound>>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

/// How a statement ended.
enum Flow {
    Next,
    Break,
    Continue,
    Return(Value),
}

/// An exception as the variable of a `catch`.
pub(crate) struct Caught(pub Exception);

/// More arguments than this are rare enough to allocate for.
const FEW: usize = 4;

impl Vm {
    pub fn new(program: Arc<Program>, globals: Globals) -> Vm {
        let strings = program.strings.iter().map(|s| Value::str(s.clone())).collect();
        let ready = program.ready.iter().map(|constant| constant.value()).collect();
        Vm {
            sites: vec![(OBJECT, None); program.sites as usize],
            bound: vec![None; program.sites as usize],
            docs: Docs::new(program.clone()),
            program: Rc::new(program),
            stack: Vec::with_capacity(64),
            base: 0,
            strings,
            ready,
            globals,
            cancel: None,
        }
    }

    /// Runs the script itself.
    pub fn main(&mut self) -> Result {
        let program = self.program.clone();
        if let Some(formula) = &program.formula {
            let value = formula.run(self)?;
            return Ok(match program.context {
                crate::context::Context::Filter => Value::Bool(value != 0.0),
                _ => Value::Double(value),
            });
        }
        if program.puts_source {
            let source = self.docs.source()?;
            if let Value::Map(params) = &self.globals.params {
                params.put_str("_source", source);
            }
        }
        self.invoke(&program.main, &[])
    }

    /// Forgets the values of the last run, which may have ended half way.
    pub fn leave(&mut self) {
        self.stack.clear();
        self.base = 0;
    }

    fn invoke(&mut self, function: &Function, args: &[Value]) -> Result {
        let _depth = meter::descend(function.depth)?;
        let _stack = meter::hold(function.slots as usize * size_of::<Value>())?;
        let start = self.stack.len();
        self.stack.extend_from_slice(args);
        self.stack.resize(start + function.slots as usize, Value::Null);
        let caller = std::mem::replace(&mut self.base, start);
        let result = self.block(&function.body);
        self.base = caller;
        self.stack.truncate(start);
        match result? {
            Flow::Return(value) => Ok(value),
            _ => Ok(Value::zero(function.returns)),
        }
    }

    pub fn check(&self) -> Result<()> {
        meter::check(self.cancel.as_ref())
    }

    // Functions as values.

    /// Calls a lambda, method reference or function made by the API.
    pub fn call(&mut self, function: &Value, args: &[Value]) -> Result {
        let Some(lambda) = function.as_obj::<Lambda>() else {
            return Err(match function {
                Value::Null => null_pointer("a function is null"),
                other => class_cast(format!("class {} is not a function", other.class_name())),
            });
        };
        meter::work(1);
        self.check()?;
        let lambda = lambda.clone();
        lambda.call(self, args)
    }

    /// Calls the function behind a lambda with the values it captured, which
    /// come before the arguments.
    pub fn call_lambda(&mut self, index: u32, mut all: Vec<Value>, args: &[Value]) -> Result {
        let program = self.program.clone();
        let function = &program.functions[index as usize];
        let types = function.params.get(all.len()..).unwrap_or_default();
        if types.len() != args.len() {
            return Err(illegal_argument(format!(
                "Incorrect number of parameters for lambda: expected [{}] but found [{}]",
                types.len(),
                args.len()
            )));
        }
        for (arg, ty) in args.iter().zip(types) {
            all.push(fit(arg.clone(), *ty)?);
        }
        self.invoke(function, &all)
    }

    pub fn call_bool(&mut self, function: &Value, args: &[Value]) -> Result<bool> {
        let result = self.call(function, args)?;
        Ok(fit(result, ty::BOOL)?.truth())
    }

    pub fn call_double(&mut self, function: &Value, args: &[Value]) -> Result<f64> {
        let result = self.call(function, args)?;
        Ok(fit(result, ty::DOUBLE)?.to_f64())
    }

    /// Calls a function that returns a whole number of a type.
    pub fn call_number(&mut self, function: &Value, args: &[Value], to: Ty) -> Result {
        let result = self.call(function, args)?;
        fit(result, to)
    }

    // Statements.

    fn block(&mut self, block: &Block) -> Result<Flow> {
        meter::work(block.cost as usize);
        self.check()?;
        for statement in &block.statements {
            match self.statement(statement)? {
                Flow::Next => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Next)
    }

    fn statement(&mut self, statement: &St) -> Result<Flow> {
        match statement {
            St::Expr(node) => {
                self.eval(node)?;
            }
            St::Declare(slot, value, ty) => {
                let value = match value {
                    Some(node) => self.eval(node)?,
                    None => Value::zero(*ty),
                };
                self.store(*slot, value);
            }
            St::Return(None) => return Ok(Flow::Return(Value::Null)),
            St::Return(Some(node)) => return self.eval(node).map(Flow::Return),
            St::If(cond, then, other) => {
                if self.truth(cond)? {
                    return self.block(then);
                }
                if let Some(other) = other {
                    return self.block(other);
                }
            }
            St::Loop { init, cond, after, body, body_first, line } => {
                if let Some(init) = init {
                    self.statement(init)?;
                }
                return self.repeat(cond.as_ref(), after.as_ref(), body, *body_first, *line);
            }
            St::ForEach { slot, over, cast, body, line } => {
                return self.for_each(*slot, over, *cast, body, *line);
            }
            St::Throw(node) => return self.throw(node),
            St::Break => return Ok(Flow::Break),
            St::Continue => return Ok(Flow::Continue),
            St::Try(body, catches) => return self.attempt(body, catches),
        }
        Ok(Flow::Next)
    }

    #[inline(never)]
    fn repeat(
        &mut self,
        cond: Option<&Node>,
        after: Option<&Node>,
        body: &Block,
        body_first: bool,
        line: u32,
    ) -> Result<Flow> {
        let mut first = body_first;
        loop {
            if !std::mem::take(&mut first)
                && let Some(cond) = cond
                && !self.truth(cond)?
            {
                return Ok(Flow::Next);
            }
            meter::iteration(self.cancel.as_ref()).map_err(|e| e.at(line))?;
            match self.block(body)? {
                Flow::Break => return Ok(Flow::Next),
                Flow::Return(value) => return Ok(Flow::Return(value)),
                Flow::Next | Flow::Continue => {}
            }
            if let Some(after) = after {
                self.eval(after)?;
            }
        }
    }

    #[inline(never)]
    fn for_each(&mut self, slot: u32, over: &Node, cast: Ty, body: &Block, line: u32) -> Result<Flow> {
        let collection = self.eval(over)?;
        let mut walk = Walk::over(self, &collection).map_err(|e| e.at(over.line))?;
        while let Some(item) = walk.next().map_err(|e| e.at(over.line))? {
            let item = if cast.is_def() {
                item
            } else {
                ops::cast(item, cast, true).map_err(|e| e.at(over.line))?
            };
            meter::iteration(self.cancel.as_ref()).map_err(|e| e.at(line))?;
            self.store(slot, item);
            match self.block(body)? {
                Flow::Break => return Ok(Flow::Next),
                Flow::Return(value) => return Ok(Flow::Return(value)),
                Flow::Next | Flow::Continue => {}
            }
        }
        Ok(Flow::Next)
    }

    #[inline(never)]
    fn throw(&mut self, node: &Node) -> Result<Flow> {
        let value = self.eval(node)?;
        let thrown = match value.as_obj::<Caught>() {
            Some(caught) => Box::new(caught.0.clone()),
            None => null_pointer("Cannot throw exception because \"null\" is null"),
        };
        Err(thrown.at(node.line))
    }

    #[inline(never)]
    fn attempt(&mut self, body: &Block, catches: &[(ClassId, u32, Block)]) -> Result<Flow> {
        let (height, base) = (self.stack.len(), self.base);
        let thrown = match self.block(body) {
            Err(thrown) if api::is_exception(thrown.class) => thrown,
            other => return other,
        };
        self.stack.truncate(height);
        self.base = base;
        for (class, slot, handler) in catches {
            if thrown.class.is_a(*class) {
                self.store(*slot, Value::obj(Caught(*thrown)));
                return self.block(handler);
            }
        }
        Err(thrown)
    }

    // Variables.

    #[inline]
    fn local(&self, slot: u32) -> &Value {
        &self.stack[self.base + slot as usize]
    }

    #[inline]
    fn store(&mut self, slot: u32, value: Value) {
        let at = self.base + slot as usize;
        self.stack[at] = value;
    }

    // Expressions.

    #[inline]
    pub fn eval(&mut self, node: &Node) -> Result {
        match self.value(node) {
            Ok(value) => Ok(value),
            Err(thrown) => Err(thrown.at(node.line)),
        }
    }

    fn value(&mut self, node: &Node) -> Result {
        Ok(match &node.op {
            Op::Null => Value::Null,
            Op::Prim(prim) => prim.value(),
            Op::Str(at) => self.strings[*at as usize].clone(),
            Op::Local(slot) => self.local(*slot).clone(),
            Op::Set(slot, value) => {
                let value = self.eval(value)?;
                self.store(*slot, value.clone());
                value
            }
            Op::Math(_, Num::Double, _) | Op::F1(..) | Op::F2(..) | Op::Score => {
                Value::Double(self.double(node)?)
            }
            Op::Math(_, Num::Int, _) => Value::Int(self.int(node)?),
            Op::Math(_, Num::Long, _) => Value::Long(self.long(node)?),
            Op::Math(op, Num::Float, two) => {
                let (a, b) = (self.double(&two.0)? as f32, self.double(&two.1)? as f32);
                Value::Float(ops::float(*op, a, b))
            }
            Op::MathDef(op, two) => {
                let (a, b) = self.both(two)?;
                ops::binary(*op, &a, &b)?
            }
            Op::Compound(op, two) => {
                let (a, b) = self.both(two)?;
                ops::compound(*op, &a, &b)?
            }
            Op::Not(_)
            | Op::And(_)
            | Op::Or(_)
            | Op::Compare(..)
            | Op::CompareDef(..)
            | Op::Equals(..)
            | Op::Same(..)
            | Op::Find(_)
            | Op::Match(_)
            | Op::InstanceOf(..)
            | Op::DocEmpty(_) => Value::Bool(self.truth(node)?),
            Op::Convert(to, inner) => match to {
                Base::Double => Value::Double(self.double(inner)?),
                Base::Long => ops::convert(Base::Long, &self.eval(inner)?),
                to => ops::convert(*to, &self.eval(inner)?),
            },
            Op::Cast(to, explicit, inner) => {
                let value = self.eval(inner)?;
                ops::cast(value, *to, *explicit)?
            }
            Op::Cond(three) => {
                if self.truth(&three.0)? {
                    self.eval(&three.1)?
                } else {
                    self.eval(&three.2)?
                }
            }
            Op::DocValue(field) => self.docs.value(*field)?,
            Op::DocSize(field) => Value::Int(self.docs.size(*field)? as i32),
            Op::Param(at) => self.globals.constants[*at as usize].clone(),
            Op::Source => self.docs.source()?,
            Op::Call(method, args) => return self.call_method(method, args),
            Op::CallDef { name, args, site } => return self.call_dynamic(name, args, *site),
            Op::GetDef { name, on, site } => {
                let on = self.eval(on)?;
                return self.get_dynamic(&on, name, *site);
            }
            Op::Index(two) => {
                let (on, at) = (self.eval(&two.0)?, self.int(&two.1)?);
                self.element(&on, at)?
            }
            Op::IndexDef(ty, two) => {
                let (on, at) = self.both(two)?;
                self.index_dynamic(&on, &at, *ty)?
            }
            _ => return self.rarer(node),
        })
    }

    /// Kept apart from `value`, whose stack frame every level of nesting pays.
    #[inline(never)]
    fn rarer(&mut self, node: &Node) -> Result {
        Ok(match &node.op {
            Op::Seq(nodes) => {
                let mut last = Value::Null;
                for node in nodes {
                    last = self.eval(node)?;
                }
                last
            }
            Op::Global(global) => self.globals.get(*global),
            Op::SetGlobal(global, value) => {
                let value = self.eval(value)?;
                self.globals.set(*global, value.clone());
                value
            }
            Op::Negate(kind, inner) => match kind {
                Num::Int => Value::Int(self.int(inner)?.wrapping_neg()),
                Num::Long => Value::Long(self.long(inner)?.wrapping_neg()),
                Num::Float => Value::Float(-(self.double(inner)? as f32)),
                Num::Double => Value::Double(-self.double(inner)?),
            },
            Op::BitNot(kind, inner) => match kind {
                Num::Int => Value::Int(!self.int(inner)?),
                _ => Value::Long(!self.long(inner)?),
            },
            Op::UnaryDef(op, inner) => {
                let value = self.eval(inner)?;
                ops::unary(*op, &value)?
            }
            Op::Elvis(two) => match self.eval(&two.0)? {
                Value::Null => self.eval(&two.1)?,
                value => value,
            },
            Op::IfPresent(slot, two) => match self.eval(&two.0)? {
                Value::Null => Value::Null,
                value => {
                    self.store(*slot, value);
                    self.eval(&two.1)?
                }
            },
            Op::Concat(parts) => self.concat(parts)?,
            Op::Check(to, inner) => {
                let value = self.eval(inner)?;
                if !value.is_null() && !value.is_a(*to) {
                    return Err(ops::wrong_class(&value, *to));
                }
                value
            }
            Op::CharToString(inner) => Value::str(self.eval(inner)?.to_text()?),
            Op::StringToChar(inner) => {
                let value = self.eval(inner)?;
                ops::single_char(value.as_str()?)?
            }
            Op::List(items) => Value::list(self.all(items)?),
            Op::Map(entries) => {
                let map = crate::map::Map::new(crate::map::MapKind::Hash);
                for (key, value) in entries {
                    let (key, value) = (self.eval(key)?, self.eval(value)?);
                    map.put(key, value);
                }
                Value::Map(map)
            }
            Op::NewArray(element, sizes) => {
                let sizes = sizes.iter().map(|s| self.int(s)).collect::<Result<Vec<_>>>()?;
                new_array(*element, &sizes)?
            }
            Op::ArrayOf(element, items) => {
                let items = self.all(items)?;
                Value::array(*element, items)
            }
            Op::ArrayLength(array) => match self.eval(array)? {
                Value::List(list) => Value::Int(list.len() as i32),
                _ => return Err(null_pointer("Cannot read the array length because the array is null")),
            },
            Op::Ready(at) => self.ready[*at as usize].clone(),
            Op::SetDef { name, parts, site } => {
                let (on, value) = self.both(parts)?;
                self.set_dynamic(&on, name, value.clone(), *site)?;
                value
            }
            Op::SetIndex(three) => {
                let (on, at, value) = (self.eval(&three.0)?, self.int(&three.1)?, self.eval(&three.2)?);
                self.set_element(&on, at, value.clone())?;
                value
            }
            Op::SetIndexDef(ty, three) => {
                let (on, at, value) = (self.eval(&three.0)?, self.eval(&three.1)?, self.eval(&three.2)?);
                self.set_index_dynamic(&on, &at, *ty, value.clone())?;
                value
            }
            Op::Function(at, args) => self.call_own(*at, args, node.line)?,
            Op::Lambda { function, captured, interface } => {
                let captured = captured.iter().map(|slot| self.local(*slot).clone()).collect();
                Value::obj(Lambda::script(*function, captured, *interface))
            }
            Op::MethodRef { class, name, interface } => {
                Value::obj(Lambda::method(*class, name.clone(), *interface))
            }
            Op::Bound { method, fixed, made_at, args, site } => {
                let bound = match &self.bound[*site as usize] {
                    Some(bound) => bound.clone(),
                    None => self.make_ready(method, fixed, *site).map_err(|thrown| thrown.at(*made_at))?,
                };
                let args = self.all(args)?;
                Value::Double(bound.call(self, &args)?)
            }
            Op::Exception(class, args) => {
                let message = match args.first() {
                    Some(node) => match self.eval(node)? {
                        Value::Null => None,
                        text => Some(text.to_text()?),
                    },
                    None => None,
                };
                Value::obj(Caught(Exception {
                    class: *class,
                    message,
                    pos: Some(node.line),
                    cause: None,
                    explained: None,
                    inner: None,
                }))
            }
            Op::Constant(constant) => (constant.value)(),
            Op::BoundRef { name, on, interface } => {
                let on = self.eval(on)?;
                if on.is_null() {
                    return Err(null_pointer(format!(
                        "cannot access method/field [{name}] from a null def reference"
                    )));
                }
                Value::obj(Lambda::bound(name.clone(), on, *interface))
            }
            Op::ArrayRef(element, interface) => Value::obj(Lambda::new_array(*element, *interface)),
            Op::Doc(field) => self.docs.object(*field)?,
            _ => Value::Null,
        })
    }

    #[inline]
    fn both(&mut self, two: &Two) -> Result<(Value, Value)> {
        let a = self.eval(&two.0)?;
        Ok((a, self.eval(&two.1)?))
    }

    fn all(&mut self, nodes: &[Node]) -> Result<Vec<Value>> {
        nodes.iter().map(|node| self.eval(node)).collect()
    }

    /// A number the compiler knows to be a `double` or `float`, or a whole
    /// number that is wanted as one.
    pub fn double(&mut self, node: &Node) -> Result<f64> {
        let result = match &node.op {
            Op::Prim(prim) => Ok(prim.value().to_f64()),
            Op::Local(slot) => Ok(self.local(*slot).to_f64()),
            Op::Score => Ok(self.globals.score),
            Op::Math(op, Num::Double, two) => {
                let a = self.double(&two.0)?;
                Ok(ops::double(*op, a, self.double(&two.1)?))
            }
            Op::F1(code, inner) => Ok(code(self.double(inner)?)),
            Op::F2(code, two) => {
                let a = self.double(&two.0)?;
                Ok(code(a, self.double(&two.1)?))
            }
            Op::Convert(Base::Double, inner) => self.double(inner),
            Op::DocValue(field) => match self.docs.number(*field)? {
                Some(number) => Ok(number),
                None => self.docs.value(*field).map(|v| v.to_f64()),
            },
            Op::Cast(to, _, inner) if *to == ty::DOUBLE => match self.eval(inner)? {
                Value::Double(v) => Ok(v),
                Value::Int(v) => Ok(v as f64),
                Value::Long(v) => Ok(v as f64),
                other => ops::cast(other, *to, false).map(|v| v.to_f64()),
            },
            _ => self.value(node).map(|v| v.to_f64()),
        };
        result.map_err(|e| e.at(node.line))
    }

    pub fn long(&mut self, node: &Node) -> Result<i64> {
        let result = match &node.op {
            Op::Prim(prim) => Ok(prim.value().to_i64()),
            Op::Local(slot) => Ok(self.local(*slot).to_i64()),
            Op::Math(op, Num::Long, two) => {
                let a = self.long(&two.0)?;
                let b = self.long(&two.1)?;
                ops::long(*op, a, b)
            }
            Op::Math(_, Num::Int, _) => self.int(node).map(|v| v as i64),
            _ => self.value(node).map(|v| v.to_i64()),
        };
        result.map_err(|e| e.at(node.line))
    }

    pub fn int(&mut self, node: &Node) -> Result<i32> {
        let result = match &node.op {
            Op::Prim(prim) => Ok(prim.value().to_i32()),
            Op::Local(slot) => Ok(self.local(*slot).to_i32()),
            Op::Math(op, Num::Int, two) => {
                let a = self.int(&two.0)?;
                let b = self.int(&two.1)?;
                ops::int(*op, a, b)
            }
            _ => self.value(node).map(|v| v.to_i32()),
        };
        result.map_err(|e| e.at(node.line))
    }

    pub fn truth(&mut self, node: &Node) -> Result<bool> {
        let result = match &node.op {
            Op::Not(inner) => self.truth(inner).map(|v| !v),
            Op::And(two) => Ok(self.truth(&two.0)? && self.truth(&two.1)?),
            Op::Or(two) => Ok(self.truth(&two.0)? || self.truth(&two.1)?),
            Op::Compare(op, kind, two) => match kind {
                Num::Int | Num::Long => {
                    let a = self.long(&two.0)?;
                    Ok(ops::compare_i64(*op, a, self.long(&two.1)?))
                }
                Num::Float | Num::Double => {
                    let a = self.double(&two.0)?;
                    Ok(ops::compare_f64(*op, a, self.double(&two.1)?))
                }
            },
            Op::CompareDef(op, two) => {
                let (a, b) = self.both(two)?;
                ops::compare(*op, &a, &b)
            }
            Op::Equals(wanted, two) => {
                let (a, b) = self.both(two)?;
                Ok(a.equals(&b) == *wanted)
            }
            Op::Same(wanted, two) => {
                let (a, b) = self.both(two)?;
                Ok(a.same(&b) == *wanted)
            }
            Op::InstanceOf(ty, inner) => Ok(self.eval(inner)?.is_a(*ty)),
            Op::Find(two) => self.matches(two, false),
            Op::Match(two) => self.matches(two, true),
            Op::DocEmpty(field) => self.docs.size(*field).map(|n| n == 0),
            _ => self.value(node).map(|v| v.truth()),
        };
        result.map_err(|e| e.at(node.line))
    }

    #[inline(never)]
    fn matches(&mut self, two: &Two, whole: bool) -> Result<bool> {
        let (text, pattern) = self.both(two)?;
        let Some(pattern) = pattern.as_obj::<crate::regexes::PatternObject>() else {
            return Err(null_pointer("a pattern is null"));
        };
        if text.is_null() {
            return Err(null_pointer("Cannot match a pattern against null"));
        }
        let text = text.to_text()?;
        meter::work(text.len());
        Ok(if whole { pattern.0.matches(&text) } else { pattern.0.finds(&text) })
    }

    #[inline(never)]
    fn concat(&mut self, parts: &[Node]) -> Result {
        // Java looks at all parts before it turns the first one into text.
        let parts = self.all(parts)?;
        let mut out = Out::new();
        for part in &parts {
            part.show(&mut out)?;
        }
        Ok(Value::str(out.finish()))
    }

    // Calls.

    fn call_method(&mut self, method: &'static Method, args: &[Node]) -> Result {
        let result = match args {
            [] => method.call(self, &[]),
            [a] => {
                let args = [self.eval(a)?];
                present(method, &args)?;
                method.call(self, &args)
            }
            [a, b] => {
                let args = [self.eval(a)?, self.eval(b)?];
                present(method, &args)?;
                method.call(self, &args)
            }
            _ => {
                let args = self.all(args)?;
                present(method, &args)?;
                method.call(self, &args)
            }
        }?;
        self.check()?;
        Ok(result)
    }

    #[cold]
    fn make_ready(&mut self, method: &Method, fixed: &[Node], site: u32) -> Result<Rc<dyn Bound>> {
        let Code::Bound { make, .. } = method.code else {
            return Err(illegal_argument("not a bound function"));
        };
        let fixed = self.all(fixed)?;
        let bound = make(self, &fixed)?;
        self.bound[site as usize] = Some(bound.clone());
        Ok(bound)
    }

    #[inline(never)]
    fn call_own(&mut self, at: u32, args: &[Node], line: u32) -> Result {
        let mut values: [Value; FEW] = Default::default();
        let called = if args.len() <= FEW {
            for (slot, arg) in values.iter_mut().zip(args) {
                *slot = self.eval(arg)?;
            }
            let program = self.program.clone();
            self.invoke(&program.functions[at as usize], &values[..args.len()])
        } else {
            let args = self.all(args)?;
            let program = self.program.clone();
            self.invoke(&program.functions[at as usize], &args)
        };
        called.map_err(|thrown| thrown.at(line))
    }

    #[inline(never)]
    fn call_dynamic(&mut self, name: &str, args: &[Node], site: u32) -> Result {
        let mut values: [Value; FEW] = Default::default();
        let mut many;
        let values = if args.len() <= FEW {
            for (slot, arg) in values.iter_mut().zip(args) {
                *slot = self.eval(arg)?;
            }
            &mut values[..args.len()]
        } else {
            many = self.all(args)?;
            &mut many[..]
        };
        let method = self.find_method(&values[0], name, args.len() - 1, site)?;
        self.fit(method, &mut values[1..])?;
        let result = method.call(self, values)?;
        self.check()?;
        Ok(result)
    }

    /// Calls a method by name, for references such as `String::length` whose
    /// receiver is only known now.
    pub fn call_named(&mut self, name: &str, args: &[Value]) -> Result {
        let Some(on) = args.first() else {
            return Err(illegal_argument(format!("[{name}] needs a receiver")));
        };
        let mut args = args.to_vec();
        let method = self.look_up(on, name, args.len() - 1)?;
        self.fit(method, &mut args[1..])?;
        method.call(self, &args)
    }

    #[inline]
    fn find_method(&mut self, on: &Value, name: &str, args: usize, site: u32) -> Result<&'static Method> {
        if let (Some(class), (known, Some(method))) = (on.class(), self.sites[site as usize])
            && class == known
        {
            return Ok(method);
        }
        let method = self.look_up(on, name, args)?;
        if let Some(class) = on.class() {
            self.sites[site as usize] = (class, Some(method));
        }
        Ok(method)
    }

    fn look_up(&self, on: &Value, name: &str, args: usize) -> Result<&'static Method> {
        if on.is_null() {
            return Err(null_pointer(format!(
                "cannot access method/field [{name}] from a null def reference"
            )));
        }
        api::method(on.class().unwrap_or(OBJECT), name, args).ok_or_else(|| {
            illegal_argument(format!("dynamic method [{}, {name}/{args}] not found", on.class_name()))
        })
    }

    /// Makes arguments fit a method found at run time.
    fn fit(&self, method: &Method, args: &mut [Value]) -> Result<()> {
        for (arg, ty) in args.iter_mut().zip(&method.params) {
            if !ty.is_def() {
                *arg = fit(std::mem::take(arg), *ty)?;
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn get_dynamic(&mut self, on: &Value, name: &str, site: u32) -> Result {
        let class = match on.class() {
            Some(class) => class,
            None if on.is_null() => {
                return Err(null_pointer(format!(
                    "cannot access method/field [{name}] from a null def reference"
                )));
            }
            None => return array_field(on, name),
        };
        let (known, found) = self.sites[site as usize];
        let getter = if known == class && found.is_some() { found } else { api::getter(class, name) };
        if let Some(method) = getter {
            self.sites[site as usize] = (class, Some(method));
            return method.call(self, std::slice::from_ref(on));
        }
        if let Some(value) = crate::docs::field_of(self, on, name)? {
            return Ok(value);
        }
        if class.is_a(MAP) {
            return api::map::get(self, on, &Value::str(name));
        }
        if class.is_a(LIST) {
            return match name.parse() {
                Ok(at) => self.element(on, at),
                Err(_) => Err(illegal_argument(format!("Illegal list shortcut value [{name}]."))),
            };
        }
        Err(illegal_argument(format!("dynamic getter [{}, {name}] not found", on.class_name())))
    }

    fn set_dynamic(&mut self, on: &Value, name: &str, value: Value, site: u32) -> Result<()> {
        let class = match on.class() {
            Some(class) => class,
            None if on.is_null() => {
                return Err(null_pointer(format!(
                    "cannot access method/field [{name}] from a null def reference"
                )));
            }
            None => OBJECT,
        };
        if let Some(method) = api::setter(class, name) {
            self.sites[site as usize] = (class, None);
            let mut args = [on.clone(), value];
            self.fit(method, &mut args[1..])?;
            method.call(self, &args)?;
            return Ok(());
        }
        if class.is_a(MAP) {
            api::map::put(self, on, Value::str(name), value)?;
            return Ok(());
        }
        if class.is_a(LIST) {
            return match name.parse() {
                Ok(at) => self.set_element(on, at, value),
                Err(_) => Err(illegal_argument(format!("Illegal list shortcut value [{name}]."))),
            };
        }
        Err(illegal_argument(format!("dynamic setter [{}, {name}] not found", on.class_name())))
    }

    // Elements.

    /// An element of a list or array, counted from the end if negative.
    pub fn element(&mut self, on: &Value, at: i32) -> Result {
        match on {
            Value::List(list) => {
                let len = list.len();
                let place = if at < 0 { at as i64 + len as i64 } else { at as i64 };
                usize::try_from(place).ok().and_then(|i| list.get(i)).ok_or_else(|| outside(list, place, len))
            }
            Value::Null => {
                Err(null_pointer("cannot access method/field [normalizeIndex] from a null def reference"))
            }
            _ => crate::docs::element(on, at),
        }
    }

    fn set_element(&mut self, on: &Value, at: i32, value: Value) -> Result<()> {
        let Value::List(list) = on else {
            return Err(match on {
                Value::Null => {
                    null_pointer("cannot access method/field [normalizeIndex] from a null def reference")
                }
                _ => throw(types::UNSUPPORTED, "doc values are unmodifiable"),
            });
        };
        let len = list.len();
        let place = if at < 0 { at as i64 + len as i64 } else { at as i64 };
        let value = match list.kind {
            ListKind::Array(element) => ops::cast(value, element, false)?,
            _ => {
                list.may_change()?;
                value
            }
        };
        match usize::try_from(place).ok().and_then(|i| list.set(i, value)) {
            Some(_) => Ok(()),
            None => Err(outside(list, place, len)),
        }
    }

    fn index_dynamic(&mut self, on: &Value, at: &Value, static_type: Ty) -> Result {
        match on.class() {
            Some(class) if class.is_a(MAP) => api::map::get(self, on, at),
            Some(class) if !class.is_a(LIST) => Err(not_indexed(on)),
            _ => {
                let at = position(on, at, static_type)?;
                self.element(on, at)
            }
        }
    }

    fn set_index_dynamic(&mut self, on: &Value, at: &Value, static_type: Ty, value: Value) -> Result<()> {
        match on.class() {
            Some(class) if class.is_a(MAP) => api::map::put(self, on, at.clone(), value).map(|_| ()),
            Some(class) if !class.is_a(LIST) => Err(not_indexed(on)),
            _ => {
                let at = position(on, at, static_type)?;
                self.set_element(on, at, value)
            }
        }
    }
}

/// Methods cannot be called on null.
#[inline]
fn present(method: &Method, args: &[Value]) -> Result<()> {
    if method.is_static || !args[0].is_null() {
        return Ok(());
    }
    Err(null_pointer(format!(
        "Cannot invoke \"{}.{}({})\" because the value is null",
        method.class.name(),
        method.name,
        method.params.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
    )))
}

/// Makes a value fit a parameter, as Java adapts what it finds at run time:
/// numbers may widen, everything else has to be of the class.
pub(crate) fn fit(value: Value, to: Ty) -> Result {
    if to.is_def() || (value.is_null() && !to.is_primitive()) {
        return Ok(value);
    }
    if to.is_primitive() {
        let Some(own) = value.runtime_type() else {
            return Err(null_pointer("a primitive argument is null"));
        };
        let own = own.unboxed();
        if own == to {
            return Ok(value);
        }
        if ops::widens(own.base, to.base) {
            return Ok(ops::convert(to.base, &value));
        }
        return Err(class_cast(format!("Cannot cast {} to {}", value.class_name(), to.boxed())));
    }
    if let (Some(lambda), Some(interface)) = (value.as_obj::<Lambda>(), to.class()) {
        return Ok(match lambda.interface {
            Some(own) if own.is_a(interface) => value,
            _ if api::is_interface(to) => Value::obj(lambda.as_interface(interface)),
            _ => value,
        });
    }
    if value.is_a(to) {
        return Ok(value);
    }
    Err(class_cast(format!("Cannot cast {} to {to}", value.class_name())))
}

/// The whole number an element is asked for by.
fn position(on: &Value, at: &Value, static_type: Ty) -> Result<i32> {
    match (at, on) {
        (Value::Int(at), _) => Ok(*at),
        (Value::Short(_) | Value::Byte(_) | Value::Char(_), _) => Ok(at.to_i32()),
        (_, Value::Null) => {
            Err(null_pointer("cannot access method/field [normalizeIndex] from a null def reference"))
        }
        (Value::Null, _) => Err(null_pointer("an index is null")),
        _ if static_type.is_def() => {
            Err(class_cast(format!("Cannot cast {} to java.lang.Integer", at.class_name())))
        }
        _ => {
            let name = static_type.to_string();
            let name = name.rsplit('.').next().unwrap_or_default();
            Err(throw(
                types::WRONG_METHOD_TYPE,
                format!("cannot convert MethodHandle(List,int)int to (Object,{name}){name}"),
            ))
        }
    }
}

#[cold]
fn not_indexed(on: &Value) -> Thrown {
    illegal_argument(format!(
        "Attempting to address a non-array-like type [{}] as an array.",
        on.class_name()
    ))
}

#[cold]
fn outside(list: &List, at: i64, len: usize) -> Thrown {
    let class = if list.is_array() { types::ARRAY_INDEX } else { types::INDEX_OUT_OF_BOUNDS };
    throw(class, format!("Index {at} out of bounds for length {len}"))
}

fn array_field(on: &Value, name: &str) -> Result {
    match (on, name) {
        (Value::List(list), "length") => Ok(Value::Int(list.len() as i32)),
        _ => Err(illegal_argument(format!(
            "Field [{name}] does not exist for array type [{}].",
            on.class_name()
        ))),
    }
}

/// `new int[2][3]` is an array of two arrays.
pub(crate) fn new_array(element: Ty, sizes: &[i32]) -> Result {
    let Some((&size, inner)) = sizes.split_first() else { return Ok(Value::Null) };
    let Ok(len) = usize::try_from(size) else {
        return Err(throw(types::NEGATIVE_ARRAY_SIZE, size.to_string()));
    };
    meter::reserve(len.saturating_mul(size_of::<Value>()))?;
    meter::work(len / 8);
    if inner.is_empty() {
        return Ok(Value::array(element, vec![Value::zero(element); len]));
    }
    let mut rows = Vec::with_capacity(len);
    for _ in 0..len {
        rows.push(new_array(element.element(), inner)?);
        meter::check(None)?;
    }
    Ok(Value::array(element, rows))
}

/// Comparison as the API uses it for sorting: a comparator or, without one,
/// the natural order.
pub(crate) fn order(vm: &mut Vm, comparator: &Value, a: &Value, b: &Value) -> Result<std::cmp::Ordering> {
    if comparator.is_null() {
        return a.compare(b);
    }
    let result = vm.call(comparator, &[a.clone(), b.clone()])?;
    Ok(ops::cast(result, ty::INT, false)?.to_i32().cmp(&0))
}

impl Object for Caught {
    fn class(&self) -> ClassId {
        self.0.class
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(self.0.class.name())?;
        match &self.0.message {
            Some(message) => {
                out.push(": ")?;
                out.push(message)
            }
            None => Ok(()),
        }
    }
}
