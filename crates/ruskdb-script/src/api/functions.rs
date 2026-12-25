//! The functional interfaces lambdas stand for, comparators, and `Optional`.

use super::Builder;
use crate::error::{Result, throw, throw_bare};
use crate::function::Lambda;
use crate::ops;
use crate::text::Out;
use crate::types::{self, ClassId, ty};
use crate::value::{Held, Object, Value};
use crate::vm::{Vm, order};

fn made(code: crate::function::Made, held: Vec<Value>, interface: ClassId) -> Result {
    Ok(Lambda::made(code, held, interface))
}

// `andThen`, `negate` and the like are the same for all interfaces.

fn and_then(vm: &mut Vm, held: &[Held], args: &[Value]) -> Result {
    let first = vm.call(&held[0].0, args)?;
    vm.call(&held[1].0, &[first])
}

/// For consumers, which hand nothing on.
fn both(vm: &mut Vm, held: &[Held], args: &[Value]) -> Result {
    vm.call(&held[0].0, args)?;
    vm.call(&held[1].0, args)
}

fn negate(vm: &mut Vm, held: &[Held], args: &[Value]) -> Result {
    vm.call_bool(&held[0].0, args).map(|v| Value::Bool(!v))
}

fn and(vm: &mut Vm, held: &[Held], args: &[Value]) -> Result {
    Ok(Value::Bool(vm.call_bool(&held[0].0, args)? && vm.call_bool(&held[1].0, args)?))
}

fn or(vm: &mut Vm, held: &[Held], args: &[Value]) -> Result {
    Ok(Value::Bool(vm.call_bool(&held[0].0, args)? || vm.call_bool(&held[1].0, args)?))
}

fn identity(_: &mut Vm, _: &[Held], args: &[Value]) -> Result {
    Ok(args.first().cloned().unwrap_or_default())
}

fn order_of(by: std::cmp::Ordering) -> Value {
    Value::Int(by as i32)
}

pub(crate) fn reverse_order() -> Value {
    Lambda::made(|_, _, a| Ok(order_of(a[1].compare(&a[0])?)), Vec::new(), types::COMPARATOR)
}

pub(crate) fn natural_order() -> Value {
    Lambda::made(|_, _, a| Ok(order_of(a[0].compare(&a[1])?)), Vec::new(), types::COMPARATOR)
}

pub(crate) fn reversed(comparator: &Value) -> Value {
    if comparator.is_null() {
        return reverse_order();
    }
    let code: crate::function::Made = |vm, held, a| Ok(order_of(order(vm, &held[0].0, &a[1], &a[0])?));
    Lambda::made(code, vec![comparator.clone()], types::COMPARATOR)
}

/// Compares what a function makes of the values.
fn by(function: &Value, comparator: Value) -> Value {
    let code: crate::function::Made = |vm, held, a| {
        let x = vm.call(&held[0].0, std::slice::from_ref(&a[0]))?;
        let y = vm.call(&held[0].0, std::slice::from_ref(&a[1]))?;
        Ok(order_of(order(vm, &held[1].0, &x, &y)?))
    };
    Lambda::made(code, vec![function.clone(), comparator], types::COMPARATOR)
}

/// Compares what a method of the values gives, such as `getKey`.
pub(crate) fn by_method(name: &'static str, comparator: Value) -> Value {
    let code: crate::function::Made = |vm, held, a| {
        let name = held[1].0.to_text()?;
        let x = vm.call_named(&name, std::slice::from_ref(&a[0]))?;
        let y = vm.call_named(&name, std::slice::from_ref(&a[1]))?;
        Ok(order_of(order(vm, &held[0].0, &x, &y)?))
    };
    Lambda::made(code, vec![comparator, Value::str(name)], types::COMPARATOR)
}

fn then(first: &Value, second: Value) -> Value {
    let code: crate::function::Made = |vm, held, a| {
        let found = order(vm, &held[0].0, &a[0], &a[1])?;
        Ok(order_of(if found.is_eq() { order(vm, &held[1].0, &a[0], &a[1])? } else { found }))
    };
    Lambda::made(code, vec![first.clone(), second], types::COMPARATOR)
}

/// Null before or after everything else.
fn nulls(comparator: &Value, first: bool) -> Value {
    let code: crate::function::Made = |vm, held, a| {
        let first = held[1].0.truth();
        Ok(order_of(match (a[0].is_null(), a[1].is_null()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => {
                if first {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            }
            (false, true) => {
                if first {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            }
            _ if held[0].0.is_null() => std::cmp::Ordering::Equal,
            _ => order(vm, &held[0].0, &a[0], &a[1])?,
        }))
    };
    Lambda::made(code, vec![comparator.clone(), Value::Bool(first)], types::COMPARATOR)
}

pub(super) fn install(b: &mut Builder) {
    install_interfaces(b);
    b.class(types::COMPARATOR)
        .interface("int compare(def, def)")
        .fixed("Comparator comparing(Function)", |_, a| Ok(by(&a[0], Value::Null)))
        .fixed("Comparator comparing(Function, Comparator)", |_, a| Ok(by(&a[0], a[1].clone())))
        .fixed("Comparator comparingDouble(ToDoubleFunction)", |_, a| Ok(by(&a[0], Value::Null)))
        .fixed("Comparator comparingInt(ToIntFunction)", |_, a| Ok(by(&a[0], Value::Null)))
        .fixed("Comparator comparingLong(ToLongFunction)", |_, a| Ok(by(&a[0], Value::Null)))
        .fixed("Comparator naturalOrder()", |_, _| Ok(natural_order()))
        .fixed("Comparator nullsFirst(Comparator)", |_, a| Ok(nulls(&a[0], true)))
        .fixed("Comparator nullsLast(Comparator)", |_, a| Ok(nulls(&a[0], false)))
        .fixed("Comparator reverseOrder()", |_, _| Ok(reverse_order()))
        .method("Comparator reversed()", |_, a| Ok(reversed(&a[0])))
        .method("Comparator thenComparing(Comparator)", |_, a| Ok(then(&a[0], a[1].clone())))
        .method("Comparator thenComparing(Function, Comparator)", |_, a| {
            Ok(then(&a[0], by(&a[1], a[2].clone())))
        })
        .method("Comparator thenComparingDouble(ToDoubleFunction)", |_, a| {
            Ok(then(&a[0], by(&a[1], Value::Null)))
        })
        .method("Comparator thenComparingInt(ToIntFunction)", |_, a| Ok(then(&a[0], by(&a[1], Value::Null))))
        .method("Comparator thenComparingLong(ToLongFunction)", |_, a| {
            Ok(then(&a[0], by(&a[1], Value::Null)))
        });
    install_optional(b);
}

fn install_interfaces(b: &mut Builder) {
    let compose: super::Native = |_, a| made(and_then, vec![a[1].clone(), a[0].clone()], types::FUNCTION);
    b.class(types::FUNCTION)
        .interface("def apply(def)")
        .fixed("Function identity()", |_, _| made(identity, Vec::new(), types::FUNCTION))
        .method("Function andThen(Function)", |_, a| made(and_then, a.to_vec(), types::FUNCTION))
        .method("Function compose(Function)", compose);
    b.class(types::BI_FUNCTION)
        .interface("def apply(def, def)")
        .method("BiFunction andThen(Function)", |_, a| made(and_then, a.to_vec(), types::BI_FUNCTION));
    b.class(types::UNARY_OPERATOR)
        .fixed("UnaryOperator identity()", |_, _| made(identity, Vec::new(), types::UNARY_OPERATOR));
    b.class(types::BINARY_OPERATOR)
        .fixed("BinaryOperator maxBy(Comparator)", |_, a| {
            made(
                |vm, held, a| {
                    Ok(if order(vm, &held[0].0, &a[0], &a[1])?.is_ge() { a[0].clone() } else { a[1].clone() })
                },
                a.to_vec(),
                types::BINARY_OPERATOR,
            )
        })
        .fixed("BinaryOperator minBy(Comparator)", |_, a| {
            made(
                |vm, held, a| {
                    Ok(if order(vm, &held[0].0, &a[0], &a[1])?.is_le() { a[0].clone() } else { a[1].clone() })
                },
                a.to_vec(),
                types::BINARY_OPERATOR,
            )
        });
    b.class(types::PREDICATE)
        .interface("boolean test(def)")
        .fixed("Predicate isEqual(def)", |_, a| {
            made(|_, held, a| Ok(Value::Bool(held[0].0.equals(&a[0]))), a.to_vec(), types::PREDICATE)
        })
        .method("Predicate and(Predicate)", |_, a| made(and, a.to_vec(), types::PREDICATE))
        .method("Predicate or(Predicate)", |_, a| made(or, a.to_vec(), types::PREDICATE))
        .method("Predicate negate()", |_, a| made(negate, a.to_vec(), types::PREDICATE));
    b.class(types::BI_PREDICATE)
        .interface("boolean test(def, def)")
        .method("BiPredicate and(BiPredicate)", |_, a| made(and, a.to_vec(), types::BI_PREDICATE))
        .method("BiPredicate or(BiPredicate)", |_, a| made(or, a.to_vec(), types::BI_PREDICATE))
        .method("BiPredicate negate()", |_, a| made(negate, a.to_vec(), types::BI_PREDICATE));
    b.class(types::CONSUMER)
        .interface("void accept(def)")
        .method("Consumer andThen(Consumer)", |_, a| made(both, a.to_vec(), types::CONSUMER));
    b.class(types::BI_CONSUMER)
        .interface("void accept(def, def)")
        .method("BiConsumer andThen(BiConsumer)", |_, a| made(both, a.to_vec(), types::BI_CONSUMER));
    for (class, signature) in [
        (types::SUPPLIER, "def get()"),
        (types::BOOLEAN_SUPPLIER, "boolean getAsBoolean()"),
        (types::INT_SUPPLIER, "int getAsInt()"),
        (types::LONG_SUPPLIER, "long getAsLong()"),
        (types::DOUBLE_SUPPLIER, "double getAsDouble()"),
        (types::INT_FUNCTION, "def apply(int)"),
        (types::LONG_FUNCTION, "def apply(long)"),
        (types::DOUBLE_FUNCTION, "def apply(double)"),
        (types::TO_INT_FUNCTION, "int applyAsInt(def)"),
        (types::TO_LONG_FUNCTION, "long applyAsLong(def)"),
        (types::TO_DOUBLE_FUNCTION, "double applyAsDouble(def)"),
        (types::TO_INT_BI_FUNCTION, "int applyAsInt(def, def)"),
        (types::TO_LONG_BI_FUNCTION, "long applyAsLong(def, def)"),
        (types::TO_DOUBLE_BI_FUNCTION, "double applyAsDouble(def, def)"),
        (types::INT_BINARY_OPERATOR, "int applyAsInt(int, int)"),
        (types::LONG_BINARY_OPERATOR, "long applyAsLong(long, long)"),
        (types::DOUBLE_BINARY_OPERATOR, "double applyAsDouble(double, double)"),
        (types::INT_TO_LONG_FUNCTION, "long applyAsLong(int)"),
        (types::INT_TO_DOUBLE_FUNCTION, "double applyAsDouble(int)"),
        (types::LONG_TO_INT_FUNCTION, "int applyAsInt(long)"),
        (types::LONG_TO_DOUBLE_FUNCTION, "double applyAsDouble(long)"),
        (types::DOUBLE_TO_INT_FUNCTION, "int applyAsInt(double)"),
        (types::DOUBLE_TO_LONG_FUNCTION, "long applyAsLong(double)"),
        (types::OBJ_INT_CONSUMER, "void accept(def, int)"),
        (types::OBJ_LONG_CONSUMER, "void accept(def, long)"),
        (types::OBJ_DOUBLE_CONSUMER, "void accept(def, double)"),
    ] {
        b.class(class).interface(signature);
    }
    install_primitive(b);
}

/// Declares the interfaces that exist once for each kind of number.
macro_rules! primitive_interfaces {
    ($b:ident, $ty:literal, $name:literal, $predicate:ident, $consumer:ident, $unary:ident) => {
        $b.class(types::$predicate)
            .interface(concat!("boolean test(", $ty, ")"))
            .method(concat!($name, "Predicate and(", $name, "Predicate)"), |_, a| {
                made(and, a.to_vec(), types::$predicate)
            })
            .method(concat!($name, "Predicate or(", $name, "Predicate)"), |_, a| {
                made(or, a.to_vec(), types::$predicate)
            })
            .method(concat!($name, "Predicate negate()"), |_, a| made(negate, a.to_vec(), types::$predicate));
        $b.class(types::$consumer)
            .interface(concat!("void accept(", $ty, ")"))
            .method(concat!($name, "Consumer andThen(", $name, "Consumer)"), |_, a| {
                made(both, a.to_vec(), types::$consumer)
            });
        $b.class(types::$unary)
            .interface(concat!($ty, " applyAs", $name, "(", $ty, ")"))
            .fixed(concat!($name, "UnaryOperator identity()"), |_, _| {
                made(identity, Vec::new(), types::$unary)
            })
            .method(concat!($name, "UnaryOperator andThen(", $name, "UnaryOperator)"), |_, a| {
                made(and_then, a.to_vec(), types::$unary)
            })
            .method(concat!($name, "UnaryOperator compose(", $name, "UnaryOperator)"), |_, a| {
                made(and_then, vec![a[1].clone(), a[0].clone()], types::$unary)
            });
    };
}

fn install_primitive(b: &mut Builder) {
    primitive_interfaces!(b, "int", "Int", INT_PREDICATE, INT_CONSUMER, INT_UNARY_OPERATOR);
    primitive_interfaces!(b, "long", "Long", LONG_PREDICATE, LONG_CONSUMER, LONG_UNARY_OPERATOR);
    primitive_interfaces!(b, "double", "Double", DOUBLE_PREDICATE, DOUBLE_CONSUMER, DOUBLE_UNARY_OPERATOR);
}

/// `Optional` and its three siblings for numbers.
pub(crate) struct Optional {
    class: ClassId,
    value: Option<Held>,
}

impl Optional {
    pub fn value(class: ClassId, value: Option<Value>) -> Value {
        Value::obj(Optional { class, value: value.map(Held) })
    }

    fn get(&self) -> Option<Value> {
        self.value.as_ref().map(|held| held.0.clone())
    }
}

impl Object for Optional {
    fn class(&self) -> ClassId {
        self.class
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(self.class.name().rsplit('.').next().unwrap_or_default())?;
        match &self.value {
            Some(value) => {
                out.push("[")?;
                value.0.show(out)?;
                out.push("]")
            }
            None => out.push(".empty"),
        }
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Optional>().is_some_and(|other| match (&self.value, &other.value) {
            (Some(a), Some(b)) => a.0.equals(&b.0),
            (None, None) => self.class == other.class,
            _ => false,
        })
    }

    fn hash_code(&self) -> i32 {
        self.value.as_ref().map_or(0, |v| v.0.hash_code())
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        self.value.iter().for_each(|v| visit(&v.0));
    }
}

fn inside(on: &Value) -> Option<Value> {
    on.as_obj::<Optional>().and_then(Optional::get)
}

fn get(on: &Value) -> Result {
    inside(on).ok_or_else(|| throw(types::NO_SUCH_ELEMENT, "No value present"))
}

fn or_throw(vm: &mut Vm, on: &Value, make: &Value) -> Result {
    match inside(on) {
        Some(value) => Ok(value),
        None => match vm.call(make, &[])?.as_obj::<crate::vm::Caught>() {
            Some(caught) => Err(Box::new(caught.0.clone())),
            None => Err(throw_bare(types::NULL_POINTER)),
        },
    }
}

macro_rules! primitive_optional {
    ($b:ident, $ty:literal, $name:literal, $class:ident, $number:ident) => {
        $b.class(types::$class)
            .fixed(concat!("Optional", $name, " empty()"), |_, _| Ok(Optional::value(types::$class, None)))
            .fixed(concat!("Optional", $name, " of(", $ty, ")"), |_, a| {
                Ok(Optional::value(types::$class, Some(a[0].clone())))
            })
            .method(concat!($ty, " getAs", $name, "()"), |_, a| get(&a[0]))
            .method(concat!("void ifPresent(", $name, "Consumer)"), if_present)
            .method("boolean isPresent()", |_, a| Ok(Value::Bool(inside(&a[0]).is_some())))
            .method(concat!($ty, " orElse(", $ty, ")"), |_, a| {
                Ok(inside(&a[0]).unwrap_or_else(|| a[1].clone()))
            })
            .method(concat!($ty, " orElseGet(", $name, "Supplier)"), |vm, a| match inside(&a[0]) {
                Some(value) => Ok(value),
                None => {
                    let value = vm.call(&a[1], &[])?;
                    ops::cast(value, ty::$number, false)
                }
            })
            .method(concat!($ty, " orElseThrow(Supplier)"), |vm, a| or_throw(vm, &a[0], &a[1]));
    };
}

fn install_optional(b: &mut Builder) {
    b.class(types::OPTIONAL)
        .fixed("Optional empty()", |_, _| Ok(Optional::value(types::OPTIONAL, None)))
        .fixed("Optional of(def)", |_, a| match &a[0] {
            Value::Null => Err(throw_bare(types::NULL_POINTER)),
            value => Ok(Optional::value(types::OPTIONAL, Some(value.clone()))),
        })
        .fixed("Optional ofNullable(def)", |_, a| {
            Ok(Optional::value(types::OPTIONAL, Some(a[0].clone()).filter(|v| !v.is_null())))
        })
        .method("Optional filter(Predicate)", |vm, a| match inside(&a[0]) {
            Some(value) if !vm.call_bool(&a[1], std::slice::from_ref(&value))? => {
                Ok(Optional::value(types::OPTIONAL, None))
            }
            _ => Ok(a[0].clone()),
        })
        .method("Optional flatMap(Function)", |vm, a| match inside(&a[0]) {
            Some(value) => vm.call(&a[1], &[value]),
            None => Ok(a[0].clone()),
        })
        .method("def get()", |_, a| get(&a[0]))
        .method("void ifPresent(Consumer)", if_present)
        .method("boolean isPresent()", |_, a| Ok(Value::Bool(inside(&a[0]).is_some())))
        .method("Optional map(Function)", |vm, a| match inside(&a[0]) {
            Some(value) => {
                let result = vm.call(&a[1], &[value])?;
                Ok(Optional::value(types::OPTIONAL, Some(result).filter(|v| !v.is_null())))
            }
            None => Ok(a[0].clone()),
        })
        .method("def orElse(def)", |_, a| Ok(inside(&a[0]).unwrap_or_else(|| a[1].clone())))
        .method("def orElseGet(Supplier)", |vm, a| match inside(&a[0]) {
            Some(value) => Ok(value),
            None => vm.call(&a[1], &[]),
        })
        .method("def orElseThrow(Supplier)", |vm, a| or_throw(vm, &a[0], &a[1]));
    primitive_optional!(b, "int", "Int", OPTIONAL_INT, INT);
    primitive_optional!(b, "long", "Long", OPTIONAL_LONG, LONG);
    primitive_optional!(b, "double", "Double", OPTIONAL_DOUBLE, DOUBLE);
}

fn if_present(vm: &mut Vm, a: &[Value]) -> Result {
    if let Some(value) = inside(&a[0]) {
        vm.call(&a[1], &[value])?;
    }
    Ok(Value::Null)
}
