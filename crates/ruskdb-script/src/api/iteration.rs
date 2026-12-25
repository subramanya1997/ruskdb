//! Iterators, and what Elasticsearch adds to everything one can iterate.

use std::cell::RefCell;
use std::rc::Rc;

use super::Builder;
use super::collections::{add, elements};
use crate::error::{Result, throw_bare};
use crate::map::{Map, MapKind};
use crate::ops::wrong_class;
use crate::text::Out;
use crate::types::{self, ty};
use crate::value::{List, ListKind, Value};
use crate::vm::Vm;
use crate::walk::{Cursor, Rest, Walk};

fn cursor(on: &Value) -> Result<&Cursor> {
    on.as_obj::<Cursor>().ok_or_else(|| wrong_class(on, ty::class(types::ITERATOR)))
}

fn next(on: &Value) -> Result<Option<Value>> {
    // An iterator that is asked for more by what it calls cannot go on.
    let mut walk = cursor(on)?.0.try_borrow_mut().map_err(|_| throw_bare(types::ILLEGAL_STATE))?;
    walk.next()
}

/// `doubleValue()` of what has to be a number.
pub(crate) fn number(value: &Value) -> Result<f64> {
    if value.is_number() {
        return Ok(value.to_f64());
    }
    if value.is_null() {
        return Err(crate::error::null_pointer(
            "Cannot invoke \"java.lang.Number.doubleValue()\" because a value is null",
        ));
    }
    super::big::to_f64(value).ok_or_else(|| wrong_class(value, ty::class(types::NUMBER)))
}

pub(crate) fn join(vm: &mut Vm, items: &Value, separator: &str) -> Result {
    let mut out = Out::new();
    for (i, item) in elements(vm, items)?.iter().enumerate() {
        if i > 0 {
            out.push(separator)?;
        }
        item.show(&mut out)?;
    }
    Ok(Value::str(out.finish()))
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::ITERATOR)
        .method("void forEachRemaining(Consumer)", |vm, a| {
            while let Some(item) = next(&a[0])? {
                vm.call(&a[1], &[item])?;
            }
            Ok(Value::Null)
        })
        .method("boolean hasNext()", |_, a| {
            Ok(Value::Bool(cursor(&a[0])?.0.try_borrow().is_ok_and(|walk| walk.has_next())))
        })
        .method("def next()", |_, a| next(&a[0])?.ok_or_else(|| throw_bare(types::NO_SUCH_ELEMENT)))
        .method("void remove()", |_, a| {
            if let Ok(mut walk) = cursor(&a[0])?.0.try_borrow_mut() {
                walk.remove()?;
            }
            Ok(Value::Null)
        });
    b.class(types::LIST_ITERATOR)
        .method("void add(def)", |_, a| {
            in_list(&a[0], |list, at, _| {
                super::collections::may_resize(list)?;
                list.extend(*at, vec![a[1].clone()])?;
                *at += 1;
                Ok(Value::Null)
            })
        })
        .method("boolean hasPrevious()", |_, a| in_list(&a[0], |_, at, _| Ok(Value::Bool(*at > 0))))
        .method("int nextIndex()", |_, a| in_list(&a[0], |_, at, _| Ok(Value::Int(*at as i32))))
        .method("def previous()", |_, a| {
            in_list(&a[0], |list, at, last| {
                let place = at.checked_sub(1).ok_or_else(|| throw_bare(types::NO_SUCH_ELEMENT))?;
                *at = place;
                *last = Some(place);
                Ok(list.get(place).unwrap_or_default())
            })
        })
        .method("int previousIndex()", |_, a| in_list(&a[0], |_, at, _| Ok(Value::Int(*at as i32 - 1))))
        .method("void set(def)", |_, a| {
            in_list(&a[0], |list, _, last| match last {
                Some(at) => {
                    list.set(*at, a[1].clone());
                    Ok(Value::Null)
                }
                None => Err(throw_bare(types::ILLEGAL_STATE)),
            })
        });
    b.class(types::PRIMITIVE_ITERATOR).method("void forEachRemaining(def)", |vm, a| {
        while let Some(item) = next(&a[0])? {
            vm.call(&a[1], &[item])?;
        }
        Ok(Value::Null)
    });
    b.class(types::SPLITERATOR)
        .method("long estimateSize()", rest_size)
        .method("long getExactSizeIfKnown()", rest_size)
        .method("void forEachRemaining(Consumer)", |vm, a| {
            while advance(vm, a)? {}
            Ok(Value::Null)
        })
        .method("boolean tryAdvance(Consumer)", |vm, a| Ok(Value::Bool(advance(vm, a)?)));
    install_additions(b);
}

pub(super) fn spliterator(vm: &mut Vm, args: &[Value]) -> Result {
    let items = elements(vm, &args[0])?.into_vec();
    Ok(Value::obj(Rest(RefCell::new(items.into_iter()))))
}

fn rest(on: &Value) -> Result<&Rest> {
    on.as_obj::<Rest>().ok_or_else(|| wrong_class(on, ty::class(types::SPLITERATOR)))
}

fn rest_size(_: &mut Vm, args: &[Value]) -> Result {
    Ok(Value::Long(rest(&args[0])?.0.borrow().len() as i64))
}

/// Passes the next element on, if there is one.
fn advance(vm: &mut Vm, args: &[Value]) -> Result<bool> {
    let next = rest(&args[0])?.0.borrow_mut().next();
    match next {
        Some(item) => vm.call(&args[1], &[item]).map(|_| true),
        None => Ok(false),
    }
}

/// Works on the place of an iterator in a list. The changes made are its own.
fn in_list(on: &Value, work: impl FnOnce(&Rc<List>, &mut usize, &mut Option<usize>) -> Result) -> Result {
    let Ok(mut walk) = cursor(on)?.0.try_borrow_mut() else { return Err(throw_bare(types::ILLEGAL_STATE)) };
    match &mut *walk {
        Walk::List { list, at, changes, last } => {
            let result = work(list, at, last);
            *changes = list.changes();
            result
        }
        _ => Err(throw_bare(types::UNSUPPORTED)),
    }
}

fn all_or_any(vm: &mut Vm, args: &[Value], stop_at: bool) -> Result {
    for item in elements(vm, &args[0])? {
        if vm.call_bool(&args[1], &[item])? == stop_at {
            return Ok(Value::Bool(stop_at));
        }
    }
    Ok(Value::Bool(!stop_at))
}

fn find_result(vm: &mut Vm, on: &Value, function: &Value, default: Value) -> Result {
    for item in elements(vm, on)? {
        let result = vm.call(function, &[item])?;
        if !result.is_null() {
            return Ok(result);
        }
    }
    Ok(default)
}

fn install_additions(b: &mut Builder) {
    b.class(types::ITERABLE)
        .method("Iterator iterator()", |vm, a| Ok(Cursor::value(Walk::over(vm, &a[0])?)))
        .method("Spliterator spliterator()", spliterator)
        .method("void forEach(Consumer)", |vm, a| {
            let mut walk = Walk::over(vm, &a[0])?;
            while let Some(item) = walk.next()? {
                vm.call(&a[1], &[item])?;
            }
            Ok(Value::Null)
        })
        .method("boolean any(Predicate)", |vm, a| all_or_any(vm, a, true))
        .method("boolean every(Predicate)", |vm, a| all_or_any(vm, a, false))
        .method("Collection asCollection()", |vm, a| as_collection(vm, &a[0]))
        .method("List asList()", |vm, a| as_collection(vm, &a[0]))
        .method("int count(Predicate)", |vm, a| {
            let mut count = 0;
            for item in elements(vm, &a[0])? {
                count += i32::from(vm.call_bool(&a[1], &[item])?);
            }
            Ok(Value::Int(count))
        })
        .method("def each(Consumer)", |vm, a| {
            for item in elements(vm, &a[0])? {
                vm.call(&a[1], &[item])?;
            }
            Ok(a[0].clone())
        })
        .method("def eachWithIndex(ObjIntConsumer)", |vm, a| {
            for (at, item) in elements(vm, &a[0])?.enumerate() {
                vm.call(&a[1], &[item, Value::Int(at as i32)])?;
            }
            Ok(a[0].clone())
        })
        .method("List findResults(Function)", |vm, a| {
            let results = List::new(ListKind::ArrayList, Vec::new());
            for item in elements(vm, &a[0])? {
                let result = vm.call(&a[1], &[item])?;
                if !result.is_null() {
                    results.push(result)?;
                }
            }
            Ok(Value::List(results))
        })
        .method("Map groupBy(Function)", |vm, a| {
            let groups = Map::new(MapKind::Linked);
            for item in elements(vm, &a[0])? {
                let by = vm.call(&a[1], std::slice::from_ref(&item))?;
                let group = match groups.get(&by) {
                    Some(group) => group,
                    None => {
                        let group = Value::list(Vec::new());
                        groups.put(by, group.clone());
                        group
                    }
                };
                add(vm, &group, item)?;
            }
            Ok(Value::Map(groups))
        })
        .method("String join(String)", |vm, a| join(vm, &a[0], a[1].as_str()?))
        .method("double sum()", |vm, a| {
            let mut sum = 0.0;
            for item in elements(vm, &a[0])? {
                sum += number(&item)?;
            }
            Ok(Value::Double(sum))
        })
        .method("double sum(ToDoubleFunction)", |vm, a| {
            let mut sum = 0.0;
            for item in elements(vm, &a[0])? {
                sum += vm.call_double(&a[1], &[item])?;
            }
            Ok(Value::Double(sum))
        });
    b.class(types::COLLECTION)
        .method("def collect(Collection, Function)", |vm, a| {
            for item in elements(vm, &a[0])? {
                let result = vm.call(&a[2], &[item])?;
                add(vm, &a[1], result)?;
            }
            Ok(a[1].clone())
        })
        .method("List collect(Function)", |vm, a| {
            let results = List::new(ListKind::ArrayList, Vec::new());
            for item in elements(vm, &a[0])? {
                results.push(vm.call(&a[1], &[item])?)?;
            }
            Ok(Value::List(results))
        })
        .method("def find(Predicate)", |vm, a| {
            for item in elements(vm, &a[0])? {
                if vm.call_bool(&a[1], std::slice::from_ref(&item))? {
                    return Ok(item);
                }
            }
            Ok(Value::Null)
        })
        .method("List findAll(Predicate)", |vm, a| Ok(Value::List(split(vm, a)?.0)))
        .method("def findResult(Function)", |vm, a| find_result(vm, &a[0], &a[1], Value::Null))
        .method("def findResult(def, Function)", |vm, a| find_result(vm, &a[0], &a[2], a[1].clone()))
        .method("List split(Predicate)", |vm, a| {
            let (yes, no) = split(vm, a)?;
            Ok(Value::list(vec![Value::List(yes), Value::List(no)]))
        });
}

/// Elements a test is true for, and the others.
fn split(vm: &mut Vm, args: &[Value]) -> Result<(Rc<List>, Rc<List>)> {
    let list = || List::new(ListKind::ArrayList, Vec::new());
    let (yes, no) = (list(), list());
    for item in elements(vm, &args[0])? {
        let found = vm.call_bool(&args[1], std::slice::from_ref(&item))?;
        if found { yes.push(item)? } else { no.push(item)? }
    }
    Ok((yes, no))
}

fn as_collection(vm: &mut Vm, on: &Value) -> Result {
    match on {
        Value::List(_) | Value::Map(_) => Ok(on.clone()),
        _ => Ok(Value::list(elements(vm, on)?.into_vec())),
    }
}
