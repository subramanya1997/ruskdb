//! `Map`, `SortedMap` and the sorted sets, and `Map.Entry`.

use std::rc::Rc;

use super::collections::View;
use super::{Builder, functions, list};
use crate::docs::{DocValues, Lookup, Stored, StoredLookup};
use crate::error::{Result, illegal_argument, null_pointer, throw_bare};
use crate::json;
use crate::map::{Map, MapKind};
use crate::meter::{self, Charged};
use crate::types::{self, ClassId, ty};
use crate::value::{List, ListKind, Object, Value};
use crate::vm::{Vm, order};
use crate::walk::{Cursor, Entry, Walk};

/// The place of a key in a sorted map, or where it would go.
fn search(vm: &mut Vm, map: &Rc<Map>, key: &Value) -> Result<std::result::Result<usize, usize>> {
    let by = map.comparator.as_ref().map_or(Value::Null, |held| held.0.clone());
    if key.is_null() && by.is_null() {
        return Err(null_pointer(
            "Cannot invoke \"java.lang.Comparable.compareTo(Object)\" because \"k1\" is null",
        ));
    }
    let (mut low, mut high) = (0, map.len());
    if high == 0 && !by.is_null() {
        // Java asks the comparator about the first key, too.
        order(vm, &by, key, key)?;
    }
    while low < high {
        let middle = (low + high) / 2;
        let Some((other, _)) = map.at(middle) else { return Ok(Err(low)) };
        match order(vm, &by, key, &other)? {
            std::cmp::Ordering::Less => high = middle,
            std::cmp::Ordering::Greater => low = middle + 1,
            std::cmp::Ordering::Equal => return Ok(Ok(middle)),
        }
    }
    Ok(Err(low))
}

pub(crate) fn may_change(map: &Map) -> Result<()> {
    match map.kind {
        MapKind::Immutable => Err(throw_bare(types::UNSUPPORTED)),
        MapKind::Frozen => Err(crate::ctx::frozen()),
        _ => Ok(()),
    }
}

/// Puts an entry into a map or an element into a set. Whether it was new, and
/// the value it replaced.
pub(crate) fn insert(vm: &mut Vm, map: &Rc<Map>, key: Value, value: Value) -> Result<(bool, Value)> {
    may_change(map)?;
    if map.kind == MapKind::Context {
        crate::ctx::may_put(vm, &key, &value)?;
    }
    if !map.is_tree() {
        let old = map.put(key, value);
        return Ok((old.is_none(), old.unwrap_or_default()));
    }
    match search(vm, map, &key)? {
        Ok(at) => Ok((false, map.set_at(at, value).unwrap_or_default())),
        Err(at) => {
            map.insert_slot(at, key, value);
            Ok((true, Value::Null))
        }
    }
}

fn find(vm: &mut Vm, map: &Rc<Map>, key: &Value) -> Result<Option<Value>> {
    if !map.is_tree() {
        return Ok(map.get(key));
    }
    Ok(search(vm, map, key)?.ok().and_then(|at| map.at(at)).map(|(_, value)| value))
}

pub(crate) fn has(vm: &mut Vm, map: &Rc<Map>, key: &Value) -> Result<bool> {
    if map.is_tree() { Ok(search(vm, map, key)?.is_ok()) } else { Ok(map.contains(key)) }
}

/// Removes an entry, and gives the value it had.
pub(crate) fn take_out(vm: &mut Vm, map: &Rc<Map>, key: &Value) -> Result<Option<Value>> {
    may_change(map)?;
    if map.kind == MapKind::Context {
        crate::ctx::may_remove(vm, key)?;
    }
    if !map.is_tree() {
        return Ok(map.remove(key));
    }
    Ok(search(vm, map, key)?.ok().and_then(|at| map.remove_slot(at)))
}

pub(crate) fn empty(vm: &Vm, map: &Rc<Map>) -> Result<()> {
    may_change(map)?;
    if map.kind == MapKind::Context {
        return Err(crate::ctx::may_not_clear(vm.program.context, map));
    }
    map.clear();
    Ok(())
}

/// The map behind a value that has entries of its own.
fn map_of(on: &Value) -> Result<&Rc<Map>> {
    match on {
        Value::Map(map) => Ok(map),
        // `doc` and `params._fields` cannot tell their entries.
        _ => Err(throw_bare(types::UNSUPPORTED)),
    }
}

/// `map.get(key)`, also for `doc` and `params._fields`.
pub(crate) fn get(vm: &mut Vm, on: &Value, key: &Value) -> Result {
    if let Value::Map(map) = on {
        return Ok(find(vm, map, key)?.unwrap_or_default());
    }
    if on.as_obj::<Lookup>().is_some() {
        let field = vm.docs.mapped(&key.to_text()?)?;
        return Ok(Value::obj(DocValues(field)));
    }
    if on.as_obj::<StoredLookup>().is_some() {
        let name = key.to_text()?;
        if !vm.docs.has(&name) {
            return Err(illegal_argument(format!("No field found for [{name}] in mapping")));
        }
        let values = vm.docs.stored(&name).iter().map(|v| json::from_json(v, MapKind::Hash)).collect();
        return Ok(Value::obj(Stored(Value::list(values))));
    }
    Err(crate::ops::wrong_class(on, ty::class(types::MAP)))
}

pub(crate) fn put(vm: &mut Vm, on: &Value, key: Value, value: Value) -> Result {
    match on {
        Value::Map(map) => insert(vm, map, key, value).map(|(_, old)| old),
        _ => Err(throw_bare(types::UNSUPPORTED)),
    }
}

pub(crate) fn entries(vm: &mut Vm, of: &Value) -> Result<Charged<(Value, Value)>> {
    let map = map_of(of)?;
    meter::reserve(map.len() * 2 * size_of::<Value>())?;
    meter::work(map.len());
    vm.check()?;
    Ok(map.entries())
}

fn put_all(vm: &mut Vm, into: &Rc<Map>, from: &Value) -> Result<()> {
    if from.is_null() {
        return Err(throw_bare(types::NULL_POINTER));
    }
    for (key, value) in entries(vm, from)? {
        insert(vm, into, key, value)?;
        vm.check()?;
    }
    Ok(())
}

fn copy(vm: &mut Vm, from: &Value, kind: MapKind) -> Result {
    if from.is_null() {
        return Err(throw_bare(types::NULL_POINTER));
    }
    let map = Map::new(kind).sized_for(super::collections::size(from));
    put_all(vm, &map, from)?;
    Ok(Value::Map(map))
}

/// `compute`, `merge` and their like: a value of null removes the key.
fn store(vm: &mut Vm, map: &Rc<Map>, key: &Value, value: Value) -> Result {
    if value.is_null() {
        take_out(vm, map, key)?;
    } else {
        insert(vm, map, key.clone(), value.clone())?;
    }
    Ok(value)
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::MAP)
        .method("void clear()", |vm, a| empty(vm, map_of(&a[0])?).map(|()| Value::Null))
        .method("def compute(def, BiFunction)", |vm, a| {
            let map = map_of(&a[0])?;
            let old = find(vm, map, &a[1])?.unwrap_or_default();
            let new = vm.call(&a[2], &[a[1].clone(), old])?;
            store(vm, map, &a[1], new)
        })
        .method("def computeIfAbsent(def, Function)", |vm, a| {
            let map = map_of(&a[0])?;
            match find(vm, map, &a[1])? {
                Some(old) if !old.is_null() => Ok(old),
                _ => {
                    let new = vm.call(&a[2], &[a[1].clone()])?;
                    if new.is_null() { Ok(new) } else { store(vm, map, &a[1], new) }
                }
            }
        })
        .method("def computeIfPresent(def, BiFunction)", |vm, a| {
            let map = map_of(&a[0])?;
            match find(vm, map, &a[1])? {
                Some(old) if !old.is_null() => {
                    let new = vm.call(&a[2], &[a[1].clone(), old])?;
                    store(vm, map, &a[1], new)
                }
                _ => Ok(Value::Null),
            }
        })
        .method("boolean containsKey(def)", |vm, a| match &a[0] {
            Value::Map(map) => has(vm, map, &a[1]).map(Value::Bool),
            _ => {
                let name = a[1].to_text()?;
                Ok(Value::Bool(vm.docs.has(&name)))
            }
        })
        .method("boolean containsValue(def)", |vm, a| {
            Ok(Value::Bool(entries(vm, &a[0])?.iter().any(|(_, v)| v.equals(&a[1]))))
        })
        .method("boolean equals(Object)", |_, a| Ok(Value::Bool(a[0].equals(&a[1]))))
        .method("void forEach(BiConsumer)", |vm, a| {
            let map = map_of(&a[0])?;
            let changes = map.changes();
            for (key, value) in entries(vm, &a[0])? {
                vm.call(&a[1], &[key, value])?;
                if map.changes() != changes {
                    return Err(throw_bare(types::CONCURRENT_MODIFICATION));
                }
            }
            Ok(Value::Null)
        })
        .method("def get(def)", |vm, a| get(vm, &a[0], &a[1]))
        .method("Object getByPath(String)", |vm, a| list::by_path(vm, &a[0], &a[1], None))
        .method("Object getByPath(String, Object)", |vm, a| list::by_path(vm, &a[0], &a[1], Some(&a[2])))
        .method("def getOrDefault(def, def)", |vm, a| match &a[0] {
            Value::Map(map) => Ok(find(vm, map, &a[1])?.unwrap_or_else(|| a[2].clone())),
            _ => {
                let name = a[1].to_text()?;
                if vm.docs.has(&name) { get(vm, &a[0], &a[1]) } else { Ok(a[2].clone()) }
            }
        })
        .method("boolean isEmpty()", |_, a| Ok(Value::Bool(map_of(&a[0])?.len() == 0)))
        .method("def merge(def, def, BiFunction)", |vm, a| {
            let map = map_of(&a[0])?;
            if a[2].is_null() {
                return Err(throw_bare(types::NULL_POINTER));
            }
            let new = match find(vm, map, &a[1])? {
                Some(old) if !old.is_null() => vm.call(&a[3], &[old, a[2].clone()])?,
                _ => a[2].clone(),
            };
            store(vm, map, &a[1], new)
        })
        .method("def put(def, def)", |vm, a| put(vm, &a[0], a[1].clone(), a[2].clone()))
        .method("void putAll(Map)", |vm, a| put_all(vm, map_of(&a[0])?, &a[1]).map(|()| Value::Null))
        .method("def putIfAbsent(def, def)", |vm, a| {
            let map = map_of(&a[0])?;
            match find(vm, map, &a[1])? {
                Some(old) if !old.is_null() => Ok(old),
                _ => insert(vm, map, a[1].clone(), a[2].clone()).map(|_| Value::Null),
            }
        })
        .method("def remove(def)", |vm, a| Ok(take_out(vm, map_of(&a[0])?, &a[1])?.unwrap_or_default()))
        .method("boolean remove(def, def)", |vm, a| {
            let map = map_of(&a[0])?;
            let same = find(vm, map, &a[1])?.is_some_and(|v| v.equals(&a[2]));
            if same {
                take_out(vm, map, &a[1])?;
            }
            Ok(Value::Bool(same))
        })
        .method("def replace(def, def)", |vm, a| {
            let map = map_of(&a[0])?;
            if !has(vm, map, &a[1])? {
                return Ok(Value::Null);
            }
            insert(vm, map, a[1].clone(), a[2].clone()).map(|(_, old)| old)
        })
        .method("boolean replace(def, def, def)", |vm, a| {
            let map = map_of(&a[0])?;
            let same = find(vm, map, &a[1])?.is_some_and(|v| v.equals(&a[2]));
            if same {
                insert(vm, map, a[1].clone(), a[3].clone())?;
            }
            Ok(Value::Bool(same))
        })
        .method("void replaceAll(BiFunction)", |vm, a| {
            let map = map_of(&a[0])?;
            for (key, value) in entries(vm, &a[0])? {
                let new = vm.call(&a[1], &[key.clone(), value])?;
                insert(vm, map, key, new)?;
            }
            Ok(Value::Null)
        })
        .method("int size()", |_, a| Ok(Value::Int(map_of(&a[0])?.len() as i32)));
    b.class(types::HASH_MAP)
        .create("()", |_, _| Ok(Value::Map(Map::new(MapKind::Hash))))
        .create("(Map)", |vm, a| copy(vm, &a[0], MapKind::Hash))
        .method("def clone()", |vm, a| copy(vm, &a[0], map_of(&a[0])?.kind));
    b.class(types::LINKED_HASH_MAP)
        .create("()", |_, _| Ok(Value::Map(Map::new(MapKind::Linked))))
        .create("(Map)", |vm, a| copy(vm, &a[0], MapKind::Linked));
    install_additions(b);
    install_sorted_map(b);
    install_sorted_set(b);
    install_entry(b);
}

/// What Elasticsearch adds to maps.
fn install_additions(b: &mut Builder) {
    b.class(types::MAP)
        .method("List collect(BiFunction)", |vm, a| {
            let results = List::new(ListKind::ArrayList, Vec::new());
            for (key, value) in entries(vm, &a[0])? {
                results.push(vm.call(&a[1], &[key, value])?)?;
            }
            Ok(Value::List(results))
        })
        .method("def collect(Collection, BiFunction)", |vm, a| {
            for (key, value) in entries(vm, &a[0])? {
                let result = vm.call(&a[2], &[key, value])?;
                super::collections::add(vm, &a[1], result)?;
            }
            Ok(a[1].clone())
        })
        .method("int count(BiPredicate)", |vm, a| {
            let mut count = 0;
            for (key, value) in entries(vm, &a[0])? {
                count += i32::from(vm.call_bool(&a[1], &[key, value])?);
            }
            Ok(Value::Int(count))
        })
        .method("def each(BiConsumer)", |vm, a| {
            for (key, value) in entries(vm, &a[0])? {
                vm.call(&a[1], &[key, value])?;
            }
            Ok(a[0].clone())
        })
        .method("boolean every(BiPredicate)", |vm, a| {
            for (key, value) in entries(vm, &a[0])? {
                if !vm.call_bool(&a[1], &[key, value])? {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        })
        .method("Map.Entry find(BiPredicate)", |vm, a| {
            let map = map_of(&a[0])?;
            for (key, value) in entries(vm, &a[0])? {
                if vm.call_bool(&a[1], &[key.clone(), value.clone()])? {
                    return Ok(crate::walk::entry_of(map, key, value));
                }
            }
            Ok(Value::Null)
        })
        .method("Map findAll(BiPredicate)", |vm, a| {
            // A sorted map stays one, and every other becomes a `HashMap`.
            let from = map_of(&a[0])?;
            let found =
                if from.is_tree() { Map::sorted(false, Value::Null) } else { Map::new(MapKind::Hash) };
            for (key, value) in entries(vm, &a[0])? {
                if vm.call_bool(&a[1], &[key.clone(), value.clone()])? {
                    insert(vm, &found, key, value)?;
                }
            }
            Ok(Value::Map(found))
        })
        .method("def findResult(BiFunction)", |vm, a| find_result(vm, &a[0], &a[1], Value::Null))
        .method("def findResult(def, BiFunction)", |vm, a| find_result(vm, &a[0], &a[2], a[1].clone()))
        .method("List findResults(BiFunction)", |vm, a| {
            let results = List::new(ListKind::ArrayList, Vec::new());
            for (key, value) in entries(vm, &a[0])? {
                let result = vm.call(&a[1], &[key, value])?;
                if !result.is_null() {
                    results.push(result)?;
                }
            }
            Ok(Value::List(results))
        })
        .method("Map groupBy(BiFunction)", |vm, a| {
            let from = map_of(&a[0])?.is_tree();
            let groups = Map::new(MapKind::Linked);
            for (key, value) in entries(vm, &a[0])? {
                let by = vm.call(&a[1], &[key.clone(), value.clone()])?;
                let group = match groups.get(&by) {
                    Some(Value::Map(group)) => group,
                    _ => {
                        let group =
                            if from { Map::sorted(false, Value::Null) } else { Map::new(MapKind::Hash) };
                        groups.put(by, Value::Map(group.clone()));
                        group
                    }
                };
                insert(vm, &group, key, value)?;
            }
            Ok(Value::Map(groups))
        });
}

fn find_result(vm: &mut Vm, on: &Value, function: &Value, default: Value) -> Result {
    for (key, value) in entries(vm, on)? {
        let result = vm.call(function, &[key, value])?;
        if !result.is_null() {
            return Ok(result);
        }
    }
    Ok(default)
}

/// Entries near a key: `ceiling`, `floor`, `higher` and `lower`.
#[derive(Clone, Copy)]
enum Near {
    Ceiling,
    Floor,
    Higher,
    Lower,
}

fn near(vm: &mut Vm, on: &Value, key: &Value, which: Near) -> Result<Option<(Value, Value)>> {
    let map = map_of(on)?;
    let found = search(vm, map, key)?;
    let at = match (which, found) {
        (Near::Ceiling, Ok(at) | Err(at)) | (Near::Floor, Ok(at)) | (Near::Higher, Err(at)) => Some(at),
        (Near::Higher, Ok(at)) => Some(at + 1),
        (Near::Floor, Err(at)) | (Near::Lower, Ok(at) | Err(at)) => at.checked_sub(1),
    };
    Ok(at.and_then(|at| map.at(at)))
}

fn first(on: &Value) -> Result<Option<(Value, Value)>> {
    Ok(map_of(on)?.at(0))
}

type Pair = Option<(Value, Value)>;

fn last(on: &Value) -> Result<Pair> {
    let map = map_of(on)?;
    Ok(map.len().checked_sub(1).and_then(|at| map.at(at)))
}

fn poll(on: &Value, end: fn(&Value) -> Result<Pair>, slot: fn(usize) -> usize) -> Result<Pair> {
    let found = end(on)?;
    if found.is_some() {
        let map = map_of(on)?;
        map.remove_slot(slot(map.len()));
    }
    Ok(found)
}

fn key_of(found: Option<(Value, Value)>) -> Value {
    found.map(|(key, _)| key).unwrap_or_default()
}

fn entry(found: Option<(Value, Value)>) -> Value {
    found.map_or(Value::Null, |(key, value)| new_entry(types::SIMPLE_IMMUTABLE_ENTRY, key, value))
}

fn required(found: Option<(Value, Value)>) -> Result {
    found.map(|(key, _)| key).ok_or_else(|| throw_bare(types::NO_SUCH_ELEMENT))
}

fn new_entry(class: ClassId, key: Value, value: Value) -> Value {
    Value::obj(Entry { map: None, class, key, value: value.into() })
}

/// The entries between two keys as a map of their own. Unlike in Java, later
/// changes do not go through to the map they are from.
fn between(vm: &mut Vm, on: &Value, from: Option<(&Value, bool)>, to: Option<(&Value, bool)>) -> Result {
    let map = map_of(on)?;
    let comparator = map.comparator.as_ref().map_or(Value::Null, |held| held.0.clone());
    let begin = match from {
        Some((key, inclusive)) => match search(vm, map, key)? {
            Ok(at) => at + usize::from(!inclusive),
            Err(at) => at,
        },
        None => 0,
    };
    let end = match to {
        Some((key, inclusive)) => match search(vm, map, key)? {
            Ok(at) => at + usize::from(inclusive),
            Err(at) => at,
        },
        None => map.len(),
    };
    if let (Some((from, _)), Some((to, _))) = (from, to)
        && order(vm, &comparator, from, to)?.is_gt()
    {
        return Err(illegal_argument("fromKey > toKey"));
    }
    let part = Map::sorted(map.set, comparator);
    for (slot, at) in (begin..end).enumerate() {
        if let Some((key, value)) = map.at(at) {
            part.insert_slot(slot, key, value);
        }
    }
    Ok(Value::Map(part))
}

fn descending(on: &Value, set: bool) -> Result {
    let map = map_of(on)?;
    let own = map.comparator.as_ref().map_or(Value::Null, |held| held.0.clone());
    let other = Map::sorted(set, functions::reversed(&own));
    for (slot, (key, value)) in map.entries().rev().enumerate() {
        other.insert_slot(slot, key, if set { Value::Null } else { value });
    }
    Ok(Value::Map(other))
}

fn install_sorted_map(b: &mut Builder) {
    b.class(types::SORTED_MAP)
        .method("Comparator comparator()", |_, a| comparator(&a[0]))
        .method("def firstKey()", |_, a| required(first(&a[0])?))
        .method("def lastKey()", |_, a| required(last(&a[0])?))
        .method("SortedMap headMap(def)", |vm, a| between(vm, &a[0], None, Some((&a[1], false))))
        .method("SortedMap subMap(def, def)", |vm, a| {
            between(vm, &a[0], Some((&a[1], true)), Some((&a[2], false)))
        })
        .method("SortedMap tailMap(def)", |vm, a| between(vm, &a[0], Some((&a[1], true)), None));
    b.class(types::NAVIGABLE_MAP)
        .method("Map.Entry ceilingEntry(def)", |vm, a| Ok(entry(near(vm, &a[0], &a[1], Near::Ceiling)?)))
        .method("def ceilingKey(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Ceiling)?)))
        .method("NavigableSet descendingKeySet()", |_, a| descending(&a[0], true))
        .method("NavigableMap descendingMap()", |_, a| descending(&a[0], false))
        .method("Map.Entry firstEntry()", |_, a| Ok(entry(first(&a[0])?)))
        .method("Map.Entry floorEntry(def)", |vm, a| Ok(entry(near(vm, &a[0], &a[1], Near::Floor)?)))
        .method("def floorKey(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Floor)?)))
        .method("NavigableMap headMap(def, boolean)", |vm, a| {
            between(vm, &a[0], None, Some((&a[1], a[2].truth())))
        })
        .method("Map.Entry higherEntry(def)", |vm, a| Ok(entry(near(vm, &a[0], &a[1], Near::Higher)?)))
        .method("def higherKey(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Higher)?)))
        .method("Map.Entry lastEntry()", |_, a| Ok(entry(last(&a[0])?)))
        .method("Map.Entry lowerEntry(def)", |vm, a| Ok(entry(near(vm, &a[0], &a[1], Near::Lower)?)))
        .method("NavigableSet navigableKeySet()", |_, a| {
            let set =
                Map::sorted(true, map_of(&a[0])?.comparator.as_ref().map_or(Value::Null, |c| c.0.clone()));
            for (slot, (key, _)) in map_of(&a[0])?.entries().enumerate() {
                set.insert_slot(slot, key, Value::Null);
            }
            Ok(Value::Map(set))
        })
        .method("Map.Entry pollFirstEntry()", |_, a| Ok(entry(poll(&a[0], first, |_| 0)?)))
        .method("Map.Entry pollLastEntry()", |_, a| Ok(entry(poll(&a[0], last, |len| len - 1)?)))
        .method("NavigableMap subMap(def, boolean, def, boolean)", |vm, a| {
            between(vm, &a[0], Some((&a[1], a[2].truth())), Some((&a[3], a[4].truth())))
        })
        .method("NavigableMap tailMap(def, boolean)", |vm, a| {
            between(vm, &a[0], Some((&a[1], a[2].truth())), None)
        });
    b.class(types::TREE_MAP)
        .create("()", |_, _| Ok(Value::Map(Map::sorted(false, Value::Null))))
        .create("(Comparator)", |_, a| Ok(Value::Map(Map::sorted(false, a[0].clone()))))
        .method("def clone()", |vm, a| between(vm, &a[0], None, None));
}

fn comparator(on: &Value) -> Result {
    Ok(map_of(on)?.comparator.as_ref().map_or(Value::Null, |held| held.0.clone()))
}

fn install_sorted_set(b: &mut Builder) {
    b.class(types::SORTED_SET)
        .method("Comparator comparator()", |_, a| comparator(&a[0]))
        .method("def first()", |_, a| required(first(&a[0])?))
        .method("SortedSet headSet(def)", |vm, a| between(vm, &a[0], None, Some((&a[1], false))))
        .method("def last()", |_, a| required(last(&a[0])?))
        .method("SortedSet subSet(def, def)", |vm, a| {
            between(vm, &a[0], Some((&a[1], true)), Some((&a[2], false)))
        })
        .method("SortedSet tailSet(def)", |vm, a| between(vm, &a[0], Some((&a[1], true)), None));
    b.class(types::NAVIGABLE_SET)
        .method("def ceiling(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Ceiling)?)))
        .method("Iterator descendingIterator()", |_, a| {
            let keys = map_of(&a[0])?.entries().rev().map(|(key, _)| key).collect();
            Ok(Cursor::value(Walk::items(keys)))
        })
        .method("NavigableSet descendingSet()", |_, a| descending(&a[0], true))
        .method("def floor(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Floor)?)))
        .method("NavigableSet headSet(def, boolean)", |vm, a| {
            between(vm, &a[0], None, Some((&a[1], a[2].truth())))
        })
        .method("def higher(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Higher)?)))
        .method("def lower(def)", |vm, a| Ok(key_of(near(vm, &a[0], &a[1], Near::Lower)?)))
        .method("def pollFirst()", |_, a| Ok(key_of(poll(&a[0], first, |_| 0)?)))
        .method("def pollLast()", |_, a| Ok(key_of(poll(&a[0], last, |len| len - 1)?)))
        .method("NavigableSet subSet(def, boolean, def, boolean)", |vm, a| {
            between(vm, &a[0], Some((&a[1], a[2].truth())), Some((&a[3], a[4].truth())))
        })
        .method("NavigableSet tailSet(def, boolean)", |vm, a| {
            between(vm, &a[0], Some((&a[1], a[2].truth())), None)
        });
    b.class(types::TREE_SET)
        .create("()", |_, _| Ok(Value::Map(Map::sorted(true, Value::Null))))
        .create("(Comparator)", |_, a| Ok(Value::Map(Map::sorted(true, a[0].clone()))))
        .method("def clone()", |vm, a| between(vm, &a[0], None, None));
}

fn entry_at(on: &Value) -> Result<&Entry> {
    on.as_obj::<Entry>().ok_or_else(|| crate::ops::wrong_class(on, ty::class(types::MAP_ENTRY)))
}

fn install_entry(b: &mut Builder) {
    b.class(types::MAP_ENTRY)
        .fixed("Comparator comparingByKey()", |_, _| Ok(functions::by_method("getKey", Value::Null)))
        .fixed("Comparator comparingByKey(Comparator)", |_, a| {
            Ok(functions::by_method("getKey", a[0].clone()))
        })
        .fixed("Comparator comparingByValue()", |_, _| Ok(functions::by_method("getValue", Value::Null)))
        .fixed("Comparator comparingByValue(Comparator)", |_, a| {
            Ok(functions::by_method("getValue", a[0].clone()))
        })
        .method("def getKey()", |_, a| Ok(entry_at(&a[0])?.key.clone()))
        .method("def getValue()", |_, a| Ok(entry_at(&a[0])?.value()))
        .method("def setValue(def)", |vm, a| {
            let entry = entry_at(&a[0])?;
            if entry.class() == types::SIMPLE_IMMUTABLE_ENTRY {
                return Err(throw_bare(types::UNSUPPORTED));
            }
            if let Some(map) = &entry.map {
                insert(vm, map, entry.key.clone(), a[1].clone())?;
            }
            Ok(entry.value.replace(a[1].clone()))
        });
    b.class(types::SIMPLE_ENTRY)
        .create("(Map.Entry)", |_, a| {
            let from = entry_at(&a[0])?;
            Ok(new_entry(types::SIMPLE_ENTRY, from.key.clone(), from.value()))
        })
        .create("(def, def)", |_, a| Ok(new_entry(types::SIMPLE_ENTRY, a[0].clone(), a[1].clone())));
    b.class(types::SIMPLE_IMMUTABLE_ENTRY)
        .create("(Map.Entry)", |_, a| {
            let from = entry_at(&a[0])?;
            Ok(new_entry(types::SIMPLE_IMMUTABLE_ENTRY, from.key.clone(), from.value()))
        })
        .create("(def, def)", |_, a| {
            Ok(new_entry(types::SIMPLE_IMMUTABLE_ENTRY, a[0].clone(), a[1].clone()))
        });
}

/// Iterates over a view of a map, for `for (e : map.entrySet())`.
pub(crate) fn walk_view(on: &Value) -> Option<Walk> {
    on.as_obj::<View>().map(|view| Walk::map(&view.map, view.part))
}
