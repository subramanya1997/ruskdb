//! Functions as values: lambdas, method references, and what the API makes
//! of them, such as the comparator behind `Comparator.comparing(f)`.

use std::rc::Rc;
use std::sync::Arc;

use crate::api;
use crate::error::{Result, class_cast, illegal_argument, null_pointer};
use crate::text::Out;
use crate::types::{self, ClassId, Ty, ty};
use crate::value::{Held, Object, Value};
use crate::vm::{Vm, new_array};

/// Runs with the values the function was made from and its arguments.
pub(crate) type Made = fn(&mut Vm, &[Held], &[Value]) -> Result;

#[derive(Clone)]
enum Code {
    /// A function of the script, with the values it captured.
    Script(u32),
    /// `Class::name`: which method it is depends on the number of arguments.
    Method(ClassId, Arc<str>),
    /// `value::name`, looked up by the class of the value.
    Bound(Arc<str>),
    NewArray(Ty),
    Made(Made),
}

#[derive(Clone)]
pub(crate) struct Lambda {
    code: Code,
    held: Rc<[Held]>,
    /// The functional interface it was made for, if that was known.
    pub interface: Option<ClassId>,
}

impl Lambda {
    fn new(code: Code, held: Vec<Value>, interface: Option<ClassId>) -> Lambda {
        Lambda { code, held: held.into_iter().map(Held).collect(), interface }
    }

    pub fn script(function: u32, captured: Vec<Value>, interface: Option<ClassId>) -> Lambda {
        Self::new(Code::Script(function), captured, interface)
    }

    pub fn method(class: ClassId, name: Arc<str>, interface: Option<ClassId>) -> Lambda {
        Self::new(Code::Method(class, name), Vec::new(), interface)
    }

    pub fn bound(name: Arc<str>, on: Value, interface: Option<ClassId>) -> Lambda {
        Self::new(Code::Bound(name), vec![on], interface)
    }

    pub fn new_array(element: Ty, interface: Option<ClassId>) -> Lambda {
        Self::new(Code::NewArray(element), Vec::new(), interface)
    }

    pub fn made(code: Made, held: Vec<Value>, interface: ClassId) -> Value {
        Value::obj(Self::new(Code::Made(code), held, Some(interface)))
    }

    pub fn as_interface(&self, interface: ClassId) -> Lambda {
        Lambda { code: self.code.clone(), held: self.held.clone(), interface: Some(interface) }
    }

    pub fn call(&self, vm: &mut Vm, args: &[Value]) -> Result {
        match &self.code {
            Code::Script(function) => {
                let captured: Vec<Value> = self.held.iter().map(|h| h.0.clone()).collect();
                vm.call_lambda(*function, captured, args)
            }
            Code::Method(class, name) => call_method(vm, *class, name, args),
            Code::Bound(name) => {
                let mut all = Vec::with_capacity(args.len() + 1);
                all.extend(self.held.iter().map(|h| h.0.clone()));
                all.extend_from_slice(args);
                vm.call_named(name, &all)
            }
            Code::NewArray(element) => {
                let size = args.first().map_or(0, Value::to_i32);
                new_array(*element, &[size])
            }
            Code::Made(code) => code(vm, &self.held, args),
        }
    }
}

fn call_method(vm: &mut Vm, class: ClassId, name: &str, args: &[Value]) -> Result {
    let Some(method) = api::referred(class, name, args.len()) else {
        return Err(illegal_argument(format!(
            "function reference [{}::{name}/{}] matching no method",
            class.name(),
            args.len()
        )));
    };
    let own = usize::from(!method.is_static);
    if own == 1 {
        let on = &args[0];
        if on.is_null() {
            return Err(null_pointer(format!("Cannot invoke \"{}.{name}()\" on null", class.name())));
        }
        if !on.is_a(ty::class(class)) {
            return Err(class_cast(format!("Cannot cast {} to {}", on.class_name(), class.name())));
        }
        // The class of the receiver may have a version of its own.
        return vm.call_named(name, args);
    }
    let mut args = args.to_vec();
    for (arg, ty) in args.iter_mut().zip(&method.params) {
        *arg = crate::vm::fit(std::mem::take(arg), *ty)?;
    }
    method.call(vm, &args)
}

impl Object for Lambda {
    fn class(&self) -> ClassId {
        self.interface.unwrap_or(types::OBJECT)
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push("Lambda")
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        self.held.iter().for_each(|h| visit(&h.0));
    }
}
