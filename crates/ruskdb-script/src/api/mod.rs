//! The Java classes and methods scripts may use, as a table. Each module
//! here declares some classes with their signatures and implements them.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::error::{Result, unsupported};
use crate::time::Temporal;
use crate::time::format::for_json;
use crate::types::{self, Base, ClassId, EXCEPTION, OBJECT, Ty, ty};
use crate::value::Value;
use crate::vm::Vm;
use crate::walk::Walk;

pub(crate) mod big;
pub(crate) mod collections;
mod collectors;
pub(crate) mod doc;
mod elastic;
mod field;
pub(crate) mod formats;
mod functions;
mod iteration;
mod list;
pub(crate) mod map;
mod misc;
pub(crate) use self::misc::buffer;
mod numbers;
pub(crate) mod printf;
mod process;
mod queue;
mod random;
mod regex;
mod score;
pub(crate) mod spans;
mod stream;
mod string;
mod string_builder;
pub(crate) mod time;
pub(crate) mod vectors;
mod write;
mod zones;

pub(crate) use collections::may_resize;
pub(crate) use iteration::number;

/// The receiver comes first, unless the method is static.
pub(crate) type Native = fn(&mut Vm, &[Value]) -> Result;

#[derive(Clone, Copy)]
pub(crate) enum Code {
    Native(Native),
    F1(fn(f64) -> f64),
    F2(fn(f64, f64) -> f64),
    /// A function made ready with its first arguments, of which there are
    /// `fixed`, when it is called for the first time.
    Bound {
        fixed: usize,
        make: Make,
    },
}

/// What a `Code::Bound` function became once its first arguments were known.
pub(crate) trait Bound {
    fn call(&self, vm: &mut Vm, args: &[Value]) -> Result<f64>;
}

pub(crate) type Make = fn(&mut Vm, &[Value]) -> Result<std::rc::Rc<dyn Bound>>;

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("code")
    }
}

#[derive(Debug)]
pub(crate) struct Method {
    pub class: ClassId,
    pub name: &'static str,
    /// Without the receiver.
    pub params: Vec<Ty>,
    pub returns: Ty,
    pub is_static: bool,
    pub code: Code,
}

impl Method {
    #[inline]
    pub fn call(&self, vm: &mut Vm, args: &[Value]) -> Result {
        match self.code {
            Code::Native(code) => code(vm, args),
            Code::F1(code) => Ok(Value::Double(code(args[0].to_f64()))),
            Code::F2(code) => Ok(Value::Double(code(args[0].to_f64(), args[1].to_f64()))),
            Code::Bound { fixed, make } => {
                let bound = make(vm, &args[..fixed])?;
                Ok(Value::Double(bound.call(vm, &args[fixed..])?))
            }
        }
    }
}

type Table = HashMap<(&'static str, usize), &'static Method>;

/// Everything a class offers, what it inherits included.
#[derive(Default)]
pub(crate) struct Class {
    methods: Table,
    statics: Table,
    /// `getName` and `isName` by `name`, and `setName`.
    getters: HashMap<String, &'static Method>,
    setters: HashMap<String, &'static Method>,
    constants: HashMap<&'static str, &'static Constant>,
    /// The method a lambda stands for, if the class is such an interface.
    single: Option<&'static Method>,
}

#[derive(Debug)]
pub(crate) struct Constant {
    pub ty: Ty,
    pub value: fn() -> Value,
}

/// Constructors are static methods under this name.
pub(crate) const NEW: &str = "<init>";

static API: LazyLock<Vec<Class>> = LazyLock::new(build);

fn class(id: ClassId) -> &'static Class {
    &API[id.0 as usize]
}

pub(crate) fn method(on: ClassId, name: &str, args: usize) -> Option<&'static Method> {
    // The table is static, so are the names in it; the key is only compared.
    class(on).methods.get(&(name, args)).copied()
}

pub(crate) fn static_method(on: ClassId, name: &str, args: usize) -> Option<&'static Method> {
    class(on).statics.get(&(name, args)).copied()
}

pub(crate) fn constructor(of: ClassId, args: usize) -> Option<&'static Method> {
    static_method(of, NEW, args)
}

/// The method `Class::name` stands for when called with this many arguments:
/// a static one, or one of the first argument.
pub(crate) fn referred(on: ClassId, name: &str, args: usize) -> Option<&'static Method> {
    static_method(on, name, args).or_else(|| method(on, name, args.checked_sub(1)?))
}

pub(crate) fn getter(on: ClassId, name: &str) -> Option<&'static Method> {
    class(on).getters.get(name).copied()
}

pub(crate) fn setter(on: ClassId, name: &str) -> Option<&'static Method> {
    class(on).setters.get(name).copied()
}

pub(crate) fn constant(on: ClassId, name: &str) -> Option<&'static Constant> {
    class(on).constants.get(name).copied()
}

pub(crate) fn single_method(interface: ClassId) -> Option<&'static Method> {
    class(interface).single
}

/// Collects what the modules declare.
#[derive(Default)]
struct Builder {
    methods: Vec<Method>,
    constants: Vec<(ClassId, &'static str, Constant)>,
    singles: Vec<(ClassId, &'static str)>,
}

/// Declares the members of one class.
struct Members<'a> {
    builder: &'a mut Builder,
    class: ClassId,
}

impl Builder {
    fn class(&mut self, class: ClassId) -> Members<'_> {
        Members { builder: self, class }
    }
}

impl Members<'_> {
    fn add(self, signature: &'static str, is_static: bool, code: Code) -> Self {
        let (returns, name, params) = read_signature(signature);
        let class = self.class;
        self.builder.methods.push(Method { class, name, params, returns, is_static, code });
        self
    }

    /// Makes the last method return a class that has no name of its own.
    fn returning(self, class: ClassId) -> Self {
        if let Some(method) = self.builder.methods.last_mut() {
            method.returns = ty::class(class);
        }
        self
    }

    /// A method, declared as in Java: `char charAt(int)`.
    fn method(self, signature: &'static str, code: Native) -> Self {
        self.add(signature, false, Code::Native(code))
    }

    fn fixed(self, signature: &'static str, code: Native) -> Self {
        self.add(signature, true, Code::Native(code))
    }

    fn f1(self, signature: &'static str, code: fn(f64) -> f64) -> Self {
        self.add(signature, true, Code::F1(code))
    }

    fn f2(self, signature: &'static str, code: fn(f64, f64) -> f64) -> Self {
        self.add(signature, true, Code::F2(code))
    }

    /// A function that looks at its first arguments once and for all.
    fn bound(self, signature: &'static str, fixed: usize, make: Make) -> Self {
        self.add(signature, true, Code::Bound { fixed, make })
    }

    /// A constructor, declared by its parameters: `(int, String)`.
    fn create(self, params: &'static str, code: Native) -> Self {
        let (_, _, params) = read_signature(params);
        let method = Method {
            class: self.class,
            name: NEW,
            params,
            returns: ty::class(self.class),
            is_static: true,
            code: Code::Native(code),
        };
        self.builder.methods.push(method);
        self
    }

    fn constant(self, signature: &'static str, value: fn() -> Value) -> Self {
        let (ty, name) = signature.split_once(' ').unwrap_or(("def", signature));
        let constant = Constant { ty: read_type(ty), value };
        self.builder.constants.push((self.class, name, constant));
        self
    }

    /// Makes the class one that lambdas can stand for.
    fn interface(self, signature: &'static str) -> Self {
        let (_, name, _) = read_signature(signature);
        self.builder.singles.push((self.class, name));
        self.method(signature, |vm, args| vm.call(&args[0], &args[1..]))
    }
}

fn read_type(text: &str) -> Ty {
    let name = text.trim_end_matches("[]");
    let dims = ((text.len() - name.len()) / 2) as u8;
    // The table is fixed, and a test reads all of it.
    Ty::named(name, dims).unwrap_or_else(|| panic!("the API names an unknown type: {text}"))
}

fn read_signature(signature: &'static str) -> (Ty, &'static str, Vec<Ty>) {
    let (head, tail) = signature.split_once('(').unwrap_or((signature, ")"));
    let (returns, name) = head.trim().split_once(' ').unwrap_or(("void", head));
    let params = tail.trim_end_matches(')').split(',').map(str::trim).filter(|p| !p.is_empty());
    (read_type(returns), name, params.map(read_type).collect())
}

/// `getName` is `name`; `isName` is, too, if it is a yes or no.
fn property<'a>(name: &'a str, prefix: &str) -> Option<String> {
    let rest: &'a str = name.strip_prefix(prefix)?;
    let first = rest.chars().next().filter(char::is_ascii_uppercase)?;
    Some(format!("{}{}", first.to_ascii_lowercase(), &rest[1..]))
}

fn build() -> Vec<Class> {
    let mut builder = Builder::default();
    for install in [
        big::install,
        collections::install,
        collectors::install,
        doc::install,
        elastic::install,
        field::install,
        formats::install,
        functions::install,
        iteration::install,
        list::install,
        map::install,
        misc::install,
        numbers::install,
        process::install,
        queue::install,
        random::install,
        regex::install,
        score::install,
        stream::install,
        string::install,
        string_builder::install,
        time::install,
        write::install,
    ] {
        install(&mut builder);
    }
    // The table lives as long as the process.
    let methods: &'static [Method] = Vec::leak(builder.methods);
    let constants: &'static [_] = Vec::leak(builder.constants);
    let mut classes: Vec<Class> = Vec::new();
    for id in ClassId::all() {
        let mut class = Class::default();
        let parents = id.parents().iter().rev().copied();
        let base = (id != OBJECT).then_some(OBJECT);
        for parent in base.into_iter().chain(parents) {
            let above: &Class = &classes[parent.0 as usize];
            class.methods.extend(&above.methods);
            class.getters.extend(above.getters.iter().map(|(n, m)| (n.clone(), *m)));
            class.setters.extend(above.setters.iter().map(|(n, m)| (n.clone(), *m)));
            class.single = class.single.or(above.single);
        }
        for method in methods.iter().filter(|m| m.class == id) {
            let key = (method.name, method.params.len());
            if method.is_static {
                class.statics.insert(key, method);
                continue;
            }
            class.methods.insert(key, method);
            if method.params.is_empty() {
                let name = property(method.name, "get").or_else(|| property(method.name, "is"));
                class.getters.extend(name.map(|n| (n, method)));
            } else if method.params.len() == 1 {
                class.setters.extend(property(method.name, "set").map(|n| (n, method)));
            }
        }
        for (_, name, constant) in constants.iter().filter(|c| c.0 == id) {
            class.constants.insert(name, constant);
        }
        for (_, name) in builder.singles.iter().filter(|s| s.0 == id) {
            class.single = methods.iter().find(|m| m.class == id && m.name == *name);
        }
        classes.push(class);
    }
    classes
}

/// Whether a lambda, a list literal or the like may take a type's place.
pub(crate) fn is_interface(ty: Ty) -> bool {
    matches!(ty.base, Base::Class(id) if ty.dims == 0 && single_method(id).is_some())
}

/// Goes over what an object is made of, if `for` can.
pub(crate) fn parts(vm: &mut Vm, of: &Value) -> Result<Option<Walk>> {
    if let Some(walk) = map::walk_view(of) {
        return Ok(Some(walk));
    }
    if field::is_vector(of) {
        let why = "Cannot iterate over single valued dense_vector field, use get() instead";
        return Err(unsupported(why));
    }
    match collections::as_list(of) {
        Some(items) => Ok(Some(Walk::items(items))),
        None => write::walk(vm, of),
    }
}

/// How JSON has values of classes it does not know: as text, or not at all.
pub(crate) fn text_for_json(value: &Value) -> Option<String> {
    if let Some(at) = value.as_obj::<Temporal>() {
        return for_json(at);
    }
    if let Some(at) = formats::instant_of(value) {
        return for_json(&Temporal::Instant(at));
    }
    let known = [types::ENUM, types::DURATION, types::PERIOD, types::LOCALE, types::IP_ADDRESS];
    let class = value.class()?;
    known.iter().any(|known| class.is_a(*known)).then(|| value.to_text().ok())?
}

pub(crate) fn is_exception(id: ClassId) -> bool {
    id.is_a(EXCEPTION)
}

/// Whether a script may give another answer the next time it is run on the
/// same documents: if it names anything that goes by the clock or by chance.
/// Says yes too often rather than not often enough.
pub fn may_change(source: &str) -> bool {
    const CHANGING: &[&str] = &[
        "DSTSavings",
        "Date",
        "currentTimeMillis",
        "getDSTSavings",
        "getRawOffset",
        "nanoTime",
        "rawOffset",
        "shuffle",
    ];
    let mut words = source.split(|c: char| !(c.is_alphanumeric() || c == '_'));
    // `Random`, `random` and `randomUUID` as well.
    words.any(|word| CHANGING.contains(&word) || word.contains("andom"))
}
