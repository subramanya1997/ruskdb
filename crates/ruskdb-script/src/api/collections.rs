//! `Collection` and `Set`: what lists, queues, sets and the views of maps
//! have in common.

use std::rc::Rc;

use super::{Builder, list, map};
use crate::docs::{DocValues, NewField};
use crate::error::{Result, null_pointer, throw_bare, unsupported};
use crate::map::{Map, MapKind};
use crate::meter::{self, Charged};
use crate::text::Out;
use crate::types::{self, ClassId, ty};
use crate::value::{List, ListKind, Object, Value};
use crate::vm::Vm;
use crate::walk::{Part, Walk, entry_of};

/// `keySet()`, `values()` and `entrySet()`: a map seen as a collection.
pub(crate) struct View {
    pub map: Rc<Map>,
    pub part: Part,
}

impl View {
    pub fn value(map: &Rc<Map>, part: Part) -> Value {
        Value::obj(View { map: map.clone(), part })
    }

    pub fn items(&self) -> Vec<Value> {
        let entries = self.map.entries();
        match self.part {
            Part::Key => entries.map(|(key, _)| key).collect(),
            Part::Value => entries.map(|(_, value)| value).collect(),
            Part::Entry => entries.map(|(key, value)| entry_of(&self.map, key, value)).collect(),
        }
    }

    fn as_set(&self) -> Value {
        let set = Map::new_set(MapKind::Hash);
        for item in self.items() {
            set.put(item, Value::Null);
        }
        Value::Map(set)
    }
}

impl Object for View {
    fn class(&self) -> ClassId {
        match self.part {
            Part::Key => types::MAP_KEYS,
            Part::Value => types::MAP_VALUES,
            Part::Entry => types::MAP_ENTRIES,
        }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        Value::list(self.items()).show(out)
    }

    fn equals(&self, other: &Value) -> bool {
        match other.as_obj::<View>() {
            _ if self.part == Part::Value => false,
            Some(view) => view.part != Part::Value && self.as_set().equals(&view.as_set()),
            None => self.as_set().equals(other),
        }
    }

    fn hash_code(&self) -> i32 {
        if self.part == Part::Value { 0 } else { self.as_set().hash_code() }
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        visit(&Value::Map(self.map.clone()));
    }
}

/// The elements of a collection that is neither a list nor a set of ours.
pub(crate) fn as_list(value: &Value) -> Option<Vec<Value>> {
    if let Some(view) = value.as_obj::<View>() {
        return Some(view.items());
    }
    if let Some(DocValues(field)) = value.as_obj() {
        return Some(field.all());
    }
    value.as_obj::<NewField>().map(|NewField(field)| field.all_new())
}

/// Copies of all elements.
pub(crate) fn elements(vm: &mut Vm, of: &Value) -> Result<Charged<Value>> {
    match of {
        Value::List(list) => {
            meter::reserve(list.len() * size_of::<Value>())?;
            Ok(list.to_vec())
        }
        _ => Walk::over(vm, of)?.rest(vm),
    }
}

pub(crate) fn size(of: &Value) -> usize {
    match of {
        Value::List(list) => list.len(),
        Value::Map(map) => map.len(),
        Value::Obj(_) => match (of.as_obj::<View>(), of.as_obj::<DocValues>(), of.as_obj::<NewField>()) {
            (Some(view), ..) => view.map.len(),
            (_, Some(doc), _) => doc.0.len(),
            (.., Some(field)) => field.0.len(),
            _ => 0,
        },
        _ => 0,
    }
}

/// Refuses to change the length of lists that have a fixed one.
pub(crate) fn may_resize(list: &List) -> Result<()> {
    match list.kind {
        ListKind::Fixed | ListKind::Array(_) => Err(throw_bare(types::UNSUPPORTED)),
        _ => list.may_change(),
    }
}

fn unmodifiable(on: &Value) -> crate::error::Thrown {
    match on.as_obj::<DocValues>() {
        Some(_) => unsupported("doc values are unmodifiable"),
        None => throw_bare(types::UNSUPPORTED),
    }
}

pub(crate) fn add(vm: &mut Vm, on: &Value, item: Value) -> Result<bool> {
    match on {
        Value::List(list) => {
            may_resize(list)?;
            match list.kind {
                ListKind::PriorityQueue => super::queue::offer(vm, list, item)?,
                ListKind::ArrayDeque if item.is_null() => return Err(throw_bare(types::NULL_POINTER)),
                _ => list.push(item)?,
            }
            Ok(true)
        }
        Value::Map(set) => map::insert(vm, set, item, Value::Null).map(|(added, _)| added),
        _ => Err(unmodifiable(on)),
    }
}

fn position(on: &[Value], item: &Value) -> Option<usize> {
    on.iter().position(|v| {
        meter::work(1);
        v.equals(item)
    })
}

pub(crate) fn contains(vm: &mut Vm, on: &Value, item: &Value) -> Result<bool> {
    match on {
        Value::List(list) => Ok(list.with(|items| position(items, item)).is_some()),
        Value::Map(set) => map::has(vm, set, item),
        _ => {
            if let Some(View { map, part: Part::Key }) = on.as_obj() {
                return map::has(vm, map, item);
            }
            Ok(position(&elements(vm, on)?, item).is_some())
        }
    }
}

/// Removes one element that equals another.
fn remove(vm: &mut Vm, on: &Value, item: &Value) -> Result<bool> {
    match on {
        Value::List(list) => {
            let Some(at) = list.with(|items| position(items, item)) else { return Ok(false) };
            list::take_out(vm, list, at)?;
            Ok(true)
        }
        Value::Map(set) => map::take_out(vm, set, item).map(|old| old.is_some()),
        _ => match on.as_obj::<View>() {
            Some(View { map, part: Part::Key }) => map::take_out(vm, map, item).map(|old| old.is_some()),
            Some(view) => {
                let at = position(&view.items(), item);
                let key = at.and_then(|at| view.map.entries().nth(at));
                match key {
                    Some((key, _)) => map::take_out(vm, &view.map, &key).map(|_| true),
                    None => Ok(false),
                }
            }
            None => Err(unmodifiable(on)),
        },
    }
}

/// Keeps the elements a test is true for. Whether any had to go.
pub(crate) fn retain(
    vm: &mut Vm,
    on: &Value,
    mut keep: impl FnMut(&mut Vm, &Value) -> Result<bool>,
) -> Result<bool> {
    let items = elements(vm, on)?;
    let _room = meter::hold(items.len())?;
    let mut stay = Vec::with_capacity(items.len());
    for item in items.iter() {
        stay.push(keep(vm, item)?);
    }
    if stay.iter().all(|s| *s) {
        return Ok(false);
    }
    if let Value::List(list) = on {
        may_resize(list)?;
        if list.len() != items.len() {
            return Err(throw_bare(types::CONCURRENT_MODIFICATION));
        }
        let kept = items.zip(&stay).filter(|(_, stay)| **stay).map(|(item, _)| item).collect();
        list.edit(|items| *items = kept);
        return Ok(true);
    }
    let (map, keys) = match (on, on.as_obj::<View>()) {
        (Value::Map(set), _) => (set.clone(), items.into_vec()),
        (_, Some(view)) => (view.map.clone(), view.map.entries().map(|(key, _)| key).collect()),
        _ => return Err(unmodifiable(on)),
    };
    for (key, _) in keys.iter().zip(&stay).filter(|(_, stay)| !**stay) {
        map::take_out(vm, &map, key)?;
    }
    Ok(true)
}

fn clear(vm: &Vm, on: &Value) -> Result<()> {
    match on {
        Value::List(list) => {
            may_resize(list)?;
            list.edit(Vec::clear);
            Ok(())
        }
        Value::Map(map) => map::empty(vm, map),
        _ => match on.as_obj::<View>() {
            Some(view) => map::empty(vm, &view.map),
            None => Err(unmodifiable(on)),
        },
    }
}

/// A quick test for membership in what may be a long list.
fn members(vm: &mut Vm, of: &Value) -> Result<Rc<Map>> {
    if of.is_null() {
        return Err(null_pointer("a collection is null"));
    }
    let set = Map::new_set(MapKind::Hash);
    for item in elements(vm, of)? {
        set.put(item, Value::Null);
    }
    Ok(set)
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::COLLECTION)
        .method("boolean add(def)", |vm, a| add(vm, &a[0], a[1].clone()).map(Value::Bool))
        .method("boolean addAll(Collection)", |vm, a| {
            let mut changed = false;
            for item in elements(vm, &a[1])? {
                changed |= add(vm, &a[0], item)?;
                vm.check()?;
            }
            Ok(Value::Bool(changed))
        })
        .method("void clear()", |vm, a| clear(vm, &a[0]).map(|()| Value::Null))
        .method("boolean contains(def)", |vm, a| contains(vm, &a[0], &a[1]).map(Value::Bool))
        .method("boolean containsAll(Collection)", |vm, a| {
            for item in elements(vm, &a[1])? {
                if !contains(vm, &a[0], &item)? {
                    return Ok(Value::Bool(false));
                }
                vm.check()?;
            }
            Ok(Value::Bool(true))
        })
        .method("boolean isEmpty()", |_, a| Ok(Value::Bool(size(&a[0]) == 0)))
        .method("boolean removeAll(Collection)", |vm, a| {
            let gone = members(vm, &a[1])?;
            retain(vm, &a[0], |_, item| Ok(!gone.contains(item))).map(Value::Bool)
        })
        .method("boolean removeIf(Predicate)", |vm, a| {
            let test = a[1].clone();
            retain(vm, &a[0], |vm, item| vm.call_bool(&test, std::slice::from_ref(item)).map(|gone| !gone))
                .map(Value::Bool)
        })
        .method("boolean retainAll(Collection)", |vm, a| {
            let kept = members(vm, &a[1])?;
            retain(vm, &a[0], |_, item| Ok(kept.contains(item))).map(Value::Bool)
        })
        .method("int size()", |_, a| Ok(Value::Int(size(&a[0]) as i32)))
        .method("Stream stream()", |_, a| Ok(super::stream::over(&a[0])))
        .method("def[] toArray()", |vm, a| Ok(Value::array(ty::DEF, elements(vm, &a[0])?.into_vec())))
        .method("def[] toArray(def[])", |vm, a| Ok(Value::array(ty::DEF, elements(vm, &a[0])?.into_vec())));
    b.class(types::SET).method("boolean remove(def)", |vm, a| remove(vm, &a[0], &a[1]).map(Value::Bool));
    b.class(types::DEQUE).method("boolean remove(def)", |vm, a| remove(vm, &a[0], &a[1]).map(Value::Bool));
    b.class(types::HASH_SET)
        .create("()", |_, _| Ok(Value::Map(Map::new_set(MapKind::Hash))))
        .create("(Collection)", |vm, a| set_of(vm, &a[0], MapKind::Hash))
        .method("def clone()", |vm, a| match &a[0] {
            Value::Map(set) => set_of(vm, &a[0], set.kind),
            _ => Ok(Value::Null),
        });
    b.class(types::LINKED_HASH_SET)
        .create("()", |_, _| Ok(Value::Map(Map::new_set(MapKind::Linked))))
        .create("(Collection)", |vm, a| set_of(vm, &a[0], MapKind::Linked));
}

/// A set with the elements of a collection.
pub(crate) fn set_of(vm: &mut Vm, from: &Value, kind: MapKind) -> Result {
    let items = elements(vm, from)?;
    // Java makes room for at least 16.
    let set = Map::new_set(kind).sized_for(items.len().max(12));
    for item in items {
        set.put(item, Value::Null);
        vm.check()?;
    }
    Ok(Value::Map(set))
}
