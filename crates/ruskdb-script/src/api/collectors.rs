//! `Collectors`: what a stream can be collected into.

use super::collections::add;
use super::functions::Optional;
use super::stream::{Exact, statistics};
use super::{Builder, map};
use crate::error::{Result, illegal_state, throw_bare};
use crate::map::{Map, MapKind};
use crate::meter::Charged;
use crate::ops::wrong_class;
use crate::text::Out;
use crate::types::{self, ClassId, Ty, ty};
use crate::value::{Held, List, ListKind, Object, Value};
use crate::vm::{Vm, order};

/// Turns all elements at once into the result.
type Run = fn(&mut Vm, &[Held], Charged<Value>) -> Result;

struct Collector {
    run: Run,
    held: Vec<Held>,
}

impl Object for Collector {
    fn class(&self) -> ClassId {
        types::COLLECTOR
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push("CollectorImpl")
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        self.held.iter().for_each(|h| visit(&h.0));
    }
}

pub(crate) fn collect(vm: &mut Vm, collector: &Value, items: Charged<Value>) -> Result {
    if collector.is_null() {
        return Err(throw_bare(types::NULL_POINTER));
    }
    let own = collector.as_obj::<Collector>();
    let own = own.ok_or_else(|| wrong_class(collector, ty::class(types::COLLECTOR)))?;
    let _depth = crate::meter::descend(3)?;
    (own.run)(vm, &own.held, items)
}

fn made(run: Run, held: &[Value]) -> Result {
    Ok(Value::obj(Collector { run, held: held.iter().cloned().map(Held).collect() }))
}

fn to_list(_: &mut Vm, _: &[Held], items: Charged<Value>) -> Result {
    Ok(Value::list(items.into_vec()))
}

fn to_set(vm: &mut Vm, _: &[Held], items: Charged<Value>) -> Result {
    let set = Map::new_set(MapKind::Hash);
    for item in items {
        set.put(item, Value::Null);
        vm.check()?;
    }
    Ok(Value::Map(set))
}

fn joining(vm: &mut Vm, held: &[Held], items: Charged<Value>) -> Result {
    let part = |at: usize| held.get(at).map_or(Ok(String::new()), |h| h.0.to_text());
    let mut out = Out::new();
    out.push(&part(1)?)?;
    let separator = part(0)?;
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push(&separator)?;
        }
        if !item.is_null() && !item.is_a(ty::class(types::CHAR_SEQUENCE)) {
            return Err(wrong_class(&item, ty::class(types::CHAR_SEQUENCE)));
        }
        item.show(&mut out)?;
        vm.check()?;
    }
    out.push(&part(2)?)?;
    Ok(Value::str(out.finish()))
}

/// What a function makes of each element, as numbers of a type.
fn mapped(vm: &mut Vm, function: &Value, items: Charged<Value>, to: Ty) -> Result<Charged<Value>> {
    let results = List::new(ListKind::ArrayList, Vec::new());
    for item in items {
        results.push(vm.call_number(function, &[item], to)?)?;
    }
    Ok(Charged::new(results.take()))
}

fn sum(numbers: Charged<Value>, to: Ty) -> Value {
    if to == ty::DOUBLE {
        let mut sum = Exact::default();
        numbers.for_each(|v| sum.add(v.to_f64()));
        return Value::Double(sum.total());
    }
    let sum = numbers.fold(0i64, |sum, v| sum.wrapping_add(v.to_i64()));
    if to == ty::INT { Value::Int(sum as i32) } else { Value::Long(sum) }
}

fn averaging(vm: &mut Vm, held: &[Held], items: Charged<Value>, to: Ty) -> Result {
    let count = items.len();
    let numbers = mapped(vm, &held[0].0, items, to)?;
    let sum = sum(numbers, if to == ty::INT { ty::LONG } else { to });
    Ok(Value::Double(if count == 0 { 0.0 } else { sum.to_f64() / count as f64 }))
}

fn extreme(vm: &mut Vm, held: &[Held], mut items: Charged<Value>, largest: bool) -> Result {
    let Some(mut best) = items.next() else { return Ok(Optional::value(types::OPTIONAL, None)) };
    for item in items {
        let found = order(vm, &held[0].0, &best, &item)?;
        if if largest { found.is_lt() } else { found.is_gt() } {
            best = item;
        }
        vm.check()?;
    }
    Ok(Optional::value(types::OPTIONAL, Some(best)))
}

/// Groups elements, and collects each group.
fn group(
    vm: &mut Vm,
    items: Charged<Value>,
    into: Value,
    mut key_of: impl FnMut(&mut Vm, &Value) -> Result,
    collector: Option<&Value>,
) -> Result {
    let Value::Map(groups) = &into else { return Err(wrong_class(&into, ty::class(types::MAP))) };
    for item in items {
        let key = key_of(vm, &item)?;
        if key.is_null() {
            return Err(crate::error::null_pointer("element cannot be mapped to a null key"));
        }
        let group = match map::get(vm, &into, &key)? {
            Value::Null => {
                let group = Value::list(Vec::new());
                map::insert(vm, groups, key, group.clone())?;
                group
            }
            group => group,
        };
        add(vm, &group, item)?;
    }
    if let Some(collector) = collector {
        for (key, items) in groups.entries() {
            let Value::List(list) = items else { continue };
            let result = collect(vm, collector, list.to_vec())?;
            map::insert(vm, groups, key, result)?;
        }
    }
    Ok(into)
}

fn grouping(vm: &mut Vm, held: &[Held], items: Charged<Value>) -> Result {
    let by = held[0].0.clone();
    let into = match held.get(2) {
        Some(factory) => vm.call(&factory.0, &[])?,
        None => Value::Map(Map::new(MapKind::Hash)),
    };
    let collector = held.get(1).map(|h| &h.0);
    group(vm, items, into, |vm, item| vm.call(&by, std::slice::from_ref(item)), collector)
}

fn partitioning(vm: &mut Vm, held: &[Held], items: Charged<Value>) -> Result {
    let test = held[0].0.clone();
    let halves = Map::new(MapKind::Linked);
    halves.put(Value::Bool(false), Value::list(Vec::new()));
    halves.put(Value::Bool(true), Value::list(Vec::new()));
    let key = |vm: &mut Vm, item: &Value| vm.call_bool(&test, std::slice::from_ref(item)).map(Value::Bool);
    group(vm, items, Value::Map(halves), key, held.get(1).map(|h| &h.0))
}

fn to_map(vm: &mut Vm, held: &[Held], items: Charged<Value>) -> Result {
    let into = match held.get(3) {
        Some(factory) => vm.call(&factory.0, &[])?,
        None => Value::Map(Map::new(MapKind::Hash)),
    };
    let Value::Map(entries) = &into else { return Err(wrong_class(&into, ty::class(types::MAP))) };
    for item in items {
        let key = vm.call(&held[0].0, std::slice::from_ref(&item))?;
        let value = vm.call(&held[1].0, &[item])?;
        if value.is_null() {
            return Err(throw_bare(types::NULL_POINTER));
        }
        let value = match (map::get(vm, &into, &key)?, held.get(2)) {
            (Value::Null, _) => value,
            (old, Some(merge)) => vm.call(&merge.0, &[old, value])?,
            (old, None) => {
                return Err(illegal_state(format!(
                    "Duplicate key {} (attempted merging values {} and {})",
                    key.to_text()?,
                    old.to_text()?,
                    value.to_text()?
                )));
            }
        };
        map::insert(vm, entries, key, value)?;
    }
    Ok(into)
}

/// `reducing(start, function)`
fn fold(vm: &mut Vm, held: &[Held], items: Charged<Value>) -> Result {
    let mut sum = held[0].0.clone();
    for item in items {
        sum = vm.call(&held[1].0, &[sum, item])?;
    }
    Ok(sum)
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::COLLECTORS)
        .fixed("Collector averagingDouble(ToDoubleFunction)", |_, a| {
            made(|vm, held, items| averaging(vm, held, items, ty::DOUBLE), a)
        })
        .fixed("Collector averagingInt(ToIntFunction)", |_, a| {
            made(|vm, held, items| averaging(vm, held, items, ty::INT), a)
        })
        .fixed("Collector averagingLong(ToLongFunction)", |_, a| {
            made(|vm, held, items| averaging(vm, held, items, ty::LONG), a)
        })
        .fixed("Collector collectingAndThen(Collector, Function)", |_, a| {
            made(
                |vm, held, items| {
                    let result = collect(vm, &held[0].0, items)?;
                    vm.call(&held[1].0, &[result])
                },
                a,
            )
        })
        .fixed("Collector counting()", |_, a| made(|_, _, items| Ok(Value::Long(items.len() as i64)), a))
        .fixed("Collector groupingBy(Function)", |_, a| made(grouping, a))
        .fixed("Collector groupingBy(Function, Collector)", |_, a| made(grouping, a))
        .fixed("Collector groupingBy(Function, Supplier, Collector)", |_, a| {
            made(grouping, &[a[0].clone(), a[2].clone(), a[1].clone()])
        })
        .fixed("Collector joining()", |_, a| made(joining, a))
        .fixed("Collector joining(CharSequence)", |_, a| made(joining, a))
        .fixed("Collector joining(CharSequence, CharSequence, CharSequence)", |_, a| made(joining, a))
        .fixed("Collector mapping(Function, Collector)", |_, a| {
            made(
                |vm, held, items| {
                    let items = mapped(vm, &held[0].0, items, ty::DEF)?;
                    collect(vm, &held[1].0, items)
                },
                a,
            )
        })
        .fixed("Collector maxBy(Comparator)", |_, a| {
            made(|vm, held, items| extreme(vm, held, items, true), a)
        })
        .fixed("Collector minBy(Comparator)", |_, a| {
            made(|vm, held, items| extreme(vm, held, items, false), a)
        })
        .fixed("Collector partitioningBy(Predicate)", |_, a| made(partitioning, a))
        .fixed("Collector partitioningBy(Predicate, Collector)", |_, a| made(partitioning, a))
        .fixed("Collector reducing(BinaryOperator)", |_, a| {
            made(
                |vm, held, mut items| {
                    let Some(mut sum) = items.next() else {
                        return Ok(Optional::value(types::OPTIONAL, None));
                    };
                    for item in items {
                        sum = vm.call(&held[0].0, &[sum, item])?;
                    }
                    Ok(Optional::value(types::OPTIONAL, Some(sum)))
                },
                a,
            )
        })
        .fixed("Collector reducing(def, BinaryOperator)", |_, a| made(fold, a))
        .fixed("Collector reducing(def, Function, BinaryOperator)", |_, a| {
            made(
                |vm, held, items| {
                    let items = mapped(vm, &held[2].0, items, ty::DEF)?;
                    fold(vm, held, items)
                },
                &[a[0].clone(), a[2].clone(), a[1].clone()],
            )
        })
        .fixed("Collector summarizingDouble(ToDoubleFunction)", |_, a| {
            made(|vm, h, i| summary(vm, h, i, ty::DOUBLE), a)
        })
        .fixed("Collector summarizingInt(ToIntFunction)", |_, a| {
            made(|vm, h, i| summary(vm, h, i, ty::INT), a)
        })
        .fixed("Collector summarizingLong(ToLongFunction)", |_, a| {
            made(|vm, h, i| summary(vm, h, i, ty::LONG), a)
        })
        .fixed("Collector summingDouble(ToDoubleFunction)", |_, a| {
            made(|vm, h, i| summing(vm, h, i, ty::DOUBLE), a)
        })
        .fixed("Collector summingInt(ToIntFunction)", |_, a| made(|vm, h, i| summing(vm, h, i, ty::INT), a))
        .fixed("Collector summingLong(ToLongFunction)", |_, a| {
            made(|vm, h, i| summing(vm, h, i, ty::LONG), a)
        })
        .fixed("Collector toCollection(Supplier)", |_, a| {
            made(
                |vm, held, items| {
                    let into = vm.call(&held[0].0, &[])?;
                    for item in items {
                        add(vm, &into, item)?;
                        vm.check()?;
                    }
                    Ok(into)
                },
                a,
            )
        })
        .fixed("Collector toList()", |_, a| made(to_list, a))
        .fixed("Collector toMap(Function, Function)", |_, a| made(to_map, a))
        .fixed("Collector toMap(Function, Function, BinaryOperator)", |_, a| made(to_map, a))
        .fixed("Collector toMap(Function, Function, BinaryOperator, Supplier)", |_, a| made(to_map, a))
        .fixed("Collector toSet()", |_, a| made(to_set, a));
}

fn summary(vm: &mut Vm, held: &[Held], items: Charged<Value>, to: Ty) -> Result {
    Ok(statistics(to, mapped(vm, &held[0].0, items, to)?))
}

fn summing(vm: &mut Vm, held: &[Held], items: Charged<Value>, to: Ty) -> Result {
    Ok(sum(mapped(vm, &held[0].0, items, to)?, to))
}
