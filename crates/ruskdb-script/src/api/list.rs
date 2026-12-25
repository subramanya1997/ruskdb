//! `List` and the classes that implement it, `Arrays` and `Collections`.

use std::rc::Rc;

use super::collections::{View, elements, may_resize, size};
use super::{Builder, collections, map, queue};
use crate::docs::DocValues;
use crate::error::{Result, illegal_argument, index_out_of_bounds, throw_bare, unsupported};
use crate::map::{Map, MapKind};
use crate::meter;
use crate::types::{self, ty};
use crate::value::{List, ListKind, Value};
use crate::vm::{Vm, order};
use crate::walk::{Cursor, Walk};

/// The list behind a value that is known to be one that can be changed.
pub(crate) fn items_of(on: &Value) -> Result<&Rc<List>> {
    match on {
        Value::List(list) => Ok(list),
        _ if on.as_obj::<DocValues>().is_some() => Err(unsupported("doc values are unmodifiable")),
        _ => Err(crate::ops::wrong_class(on, ty::class(types::LIST))),
    }
}

/// The list itself, or a copy of what `doc['f']` and the like hold.
fn readable(vm: &mut Vm, on: &Value) -> Result<Rc<List>> {
    match on {
        Value::List(list) => Ok(list.clone()),
        _ => Ok(List::new(ListKind::ArrayList, elements(vm, on)?.into_vec())),
    }
}

pub(crate) fn first_at(list: &List, item: &Value, from_end: bool) -> Option<usize> {
    list.with(|items| {
        let mut same = |v: &Value| {
            meter::work(1);
            v.equals(item)
        };
        if from_end { items.iter().rposition(&mut same) } else { items.iter().position(&mut same) }
    })
}

/// Removes the element at a place that exists.
pub(crate) fn take_out(vm: &mut Vm, list: &Rc<List>, at: usize) -> Result {
    may_resize(list)?;
    if list.kind == ListKind::PriorityQueue {
        return queue::remove_at(vm, list, at);
    }
    meter::work(list.len().saturating_sub(at) / 16);
    Ok(list.edit(|items| if at < items.len() { items.remove(at) } else { Value::Null }))
}

fn place(at: i32, len: usize) -> Result<usize> {
    usize::try_from(at)
        .ok()
        .filter(|at| *at < len)
        .ok_or_else(|| index_out_of_bounds(format!("Index {at} out of bounds for length {len}")))
}

/// Where something may be inserted, the end included.
fn gap(at: i32, len: usize) -> Result<usize> {
    usize::try_from(at)
        .ok()
        .filter(|at| *at <= len)
        .ok_or_else(|| index_out_of_bounds(format!("Index: {at}, Size: {len}")))
}

fn new_list(vm: &mut Vm, from: &Value, kind: ListKind) -> Result {
    if from.is_null() {
        return Err(throw_bare(types::NULL_POINTER));
    }
    Ok(Value::List(List::new(kind, elements(vm, from)?.into_vec())))
}

/// Sorts by a comparator, or the natural order if that is null. Elements that
/// are the same to it stay in order.
pub(crate) fn sort(vm: &mut Vm, mut items: Vec<Value>, by: &Value) -> Result<Vec<Value>> {
    let len = items.len();
    meter::work(len / 4 * (usize::BITS - len.leading_zeros()) as usize);
    vm.check()?;
    if by.is_null() && plain(&items) {
        items.sort_by(|a, b| a.compare(b).unwrap_or(std::cmp::Ordering::Equal));
        return Ok(items);
    }
    let _room = meter::hold(len * 2 * size_of::<Value>())?;
    merge_sort(vm, items, by)
}

/// Whether all are of one simple class, so that comparing them cannot fail.
fn plain(items: &[Value]) -> bool {
    let Some(first) = items.first() else { return true };
    let kind = std::mem::discriminant(first);
    !first.is_null() && !first.may_refer() && items.iter().all(|v| std::mem::discriminant(v) == kind)
}

fn merge_sort(vm: &mut Vm, mut items: Vec<Value>, by: &Value) -> Result<Vec<Value>> {
    if items.len() < 2 {
        return Ok(items);
    }
    let right = items.split_off(items.len().div_ceil(2));
    let left = merge_sort(vm, items, by)?;
    let right = merge_sort(vm, right, by)?;
    let mut sorted = Vec::with_capacity(left.len() + right.len());
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        // The later one asks, as in Java, which shows in messages.
        let next = if order(vm, by, b, a)?.is_lt() { right.next() } else { left.next() };
        sorted.extend(next);
    }
    sorted.extend(left);
    sorted.extend(right);
    Ok(sorted)
}

fn sort_in_place(vm: &mut Vm, on: &Value, by: &Value) -> Result {
    let list = items_of(on)?;
    list.may_change()?;
    let changes = list.changes();
    let sorted = sort(vm, list.to_vec().into_vec(), by)?;
    if list.changes() != changes {
        return Err(throw_bare(types::CONCURRENT_MODIFICATION));
    }
    list.edit(|items| *items = sorted);
    Ok(Value::Null)
}

/// The largest or smallest element.
fn extreme(vm: &mut Vm, of: &Value, by: &Value, largest: bool) -> Result {
    let mut items = elements(vm, of)?;
    let Some(mut best) = items.next() else { return Err(throw_bare(types::NO_SUCH_ELEMENT)) };
    for item in items {
        let found = order(vm, by, &item, &best)?;
        if if largest { found.is_gt() } else { found.is_lt() } {
            best = item;
        }
        vm.check()?;
    }
    Ok(best)
}

/// Follows a path such as `a.b.0` through maps and lists.
pub(crate) fn by_path(vm: &mut Vm, on: &Value, path: &Value, default: Option<&Value>) -> Result {
    let path = path.as_str()?;
    let mut found = on.clone();
    for part in path.split('.') {
        let next = match &found {
            Value::Map(map) => {
                let key = Value::str(part);
                if map::has(vm, map, &key)? { Some(map::get(vm, &found, &key)?) } else { None }
            }
            Value::List(list) => match part.parse::<usize>() {
                Ok(at) => list.get(at),
                Err(_) => {
                    return Err(illegal_argument(format!(
                        "Could not parse [{part}] as a int index into list at path [{path}]"
                    )));
                }
            },
            _ => None,
        };
        match (next, default) {
            (Some(next), _) => found = next,
            (None, Some(default)) => return Ok(default.clone()),
            (None, None) => return Err(illegal_argument(format!("Could not find value at path [{path}]"))),
        }
    }
    Ok(found)
}

/// A list that cannot be changed.
pub(crate) fn immutable(items: Vec<Value>) -> Value {
    Value::List(List::new(ListKind::Immutable, items))
}

fn set_at(on: &Value, at: i32, value: &Value) -> Result {
    let list = items_of(on)?;
    list.may_change()?;
    let at = place(at, list.len())?;
    Ok(list.set(at, value.clone()).unwrap_or_default())
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::LIST)
        .method("void add(int, def)", |_, a| {
            let list = items_of(&a[0])?;
            may_resize(list)?;
            let at = gap(a[1].to_i32(), list.len())?;
            list.extend(at, vec![a[2].clone()])?;
            Ok(Value::Null)
        })
        .method("boolean addAll(int, Collection)", |vm, a| {
            let list = items_of(&a[0])?;
            may_resize(list)?;
            let at = gap(a[1].to_i32(), list.len())?;
            let more = elements(vm, &a[2])?.into_vec();
            let any = !more.is_empty();
            list.extend(at, more)?;
            Ok(Value::Bool(any))
        })
        .method("def get(int)", |_, a| match &a[0] {
            Value::List(list) => {
                let at = place(a[1].to_i32(), list.len())?;
                Ok(list.get(at).unwrap_or_default())
            }
            other => match other.as_obj::<DocValues>() {
                Some(DocValues(field)) => crate::docs::value_at(field, a[1].to_i64()),
                None => Err(throw_bare(types::UNSUPPORTED)),
            },
        })
        .method("Object getByPath(String)", |vm, a| by_path(vm, &a[0], &a[1], None))
        .method("Object getByPath(String, Object)", |vm, a| by_path(vm, &a[0], &a[1], Some(&a[2])))
        .method("int getLength()", |_, a| Ok(Value::Int(size(&a[0]) as i32)))
        .method("int indexOf(def)", |vm, a| {
            Ok(Value::Int(first_at(&*readable(vm, &a[0])?, &a[1], false).map_or(-1, |at| at as i32)))
        })
        .method("int lastIndexOf(def)", |vm, a| {
            Ok(Value::Int(first_at(&*readable(vm, &a[0])?, &a[1], true).map_or(-1, |at| at as i32)))
        })
        .method("ListIterator listIterator()", |vm, a| Ok(Cursor::value(Walk::over(vm, &a[0])?)))
        .method("ListIterator listIterator(int)", |vm, a| {
            let list = readable(vm, &a[0])?;
            let at = gap(a[1].to_i32(), list.len())?;
            let changes = list.changes();
            Ok(Cursor::value(Walk::List { list, at, changes, last: None }))
        })
        .method("def remove(int)", |vm, a| {
            let Ok(list) = items_of(&a[0]) else { return Err(throw_bare(types::UNSUPPORTED)) };
            may_resize(list)?;
            let at = place(a[1].to_i32(), list.len())?;
            take_out(vm, list, at)
        })
        .method("void replaceAll(UnaryOperator)", |vm, a| {
            let list = items_of(&a[0])?;
            for (at, item) in list.to_vec().enumerate() {
                let value = vm.call(&a[1], &[item])?;
                set_at(&a[0], at as i32, &value)?;
            }
            Ok(Value::Null)
        })
        .method("def set(int, def)", |_, a| set_at(&a[0], a[1].to_i32(), &a[2]))
        .method("void sort(Comparator)", |vm, a| sort_in_place(vm, &a[0], &a[1]))
        .method("List subList(int, int)", |vm, a| {
            let list = readable(vm, &a[0])?;
            let (from, to) = (a[1].to_i32(), a[2].to_i32());
            if from < 0 {
                return Err(index_out_of_bounds(format!("fromIndex = {from}")));
            }
            if to as i64 > list.len() as i64 {
                return Err(index_out_of_bounds(format!("toIndex = {to}")));
            }
            if from > to {
                return Err(illegal_argument(format!("fromIndex({from}) > toIndex({to})")));
            }
            let part = Vec::from(&list.to_vec()[from as usize..to as usize]);
            Ok(Value::List(List::part(&list, from as usize, part)))
        });
    b.class(types::ARRAY_LIST)
        .create("()", |_, _| Ok(Value::list(Vec::new())))
        .create("(Collection)", |vm, a| new_list(vm, &a[0], ListKind::ArrayList))
        .method("def clone()", |vm, a| new_list(vm, &a[0], ListKind::ArrayList))
        .method("void trimToSize()", |_, _| Ok(Value::Null));
    b.class(types::LINKED_LIST)
        .create("()", |_, _| Ok(Value::List(List::new(ListKind::LinkedList, Vec::new()))))
        .create("(Collection)", |vm, a| new_list(vm, &a[0], ListKind::LinkedList))
        .method("def clone()", |vm, a| new_list(vm, &a[0], ListKind::LinkedList));
    install_vector(b);
    b.class(types::ARRAYS)
        .fixed("List asList(Object[])", |vm, a| {
            Ok(Value::List(List::new(ListKind::Fixed, elements(vm, &a[0])?.into_vec())))
        })
        .fixed("String deepToString(Object[])", |_, a| {
            let mut out = crate::text::Out::new();
            deep_show(&a[0], &mut out)?;
            Ok(Value::str(out.finish()))
        })
        .fixed("boolean deepEquals(Object[], Object[])", |_, a| Ok(Value::Bool(deep_equals(&a[0], &a[1]))))
        .fixed("int deepHashCode(Object[])", |_, a| Ok(Value::Int(deep_hash(&a[0]))));
    install_collections(b);
}

fn install_vector(b: &mut Builder) {
    b.class(types::VECTOR)
        .create("()", |_, _| Ok(Value::List(List::new(ListKind::Vector, Vec::new()))))
        .create("(Collection)", |vm, a| new_list(vm, &a[0], ListKind::Vector))
        .method("void addElement(def)", |vm, a| {
            collections::add(vm, &a[0], a[1].clone()).map(|_| Value::Null)
        })
        .method("def clone()", |vm, a| new_list(vm, &a[0], ListKind::Vector))
        .method("def elementAt(int)", |_, a| {
            let list = items_of(&a[0])?;
            Ok(list.get(place(a[1].to_i32(), list.len())?).unwrap_or_default())
        })
        .method("def firstElement()", |_, a| {
            items_of(&a[0])?.get(0).ok_or_else(|| throw_bare(types::NO_SUCH_ELEMENT))
        })
        .method("void insertElementAt(def, int)", |_, a| {
            let list = items_of(&a[0])?;
            list.extend(gap(a[2].to_i32(), list.len())?, vec![a[1].clone()])?;
            Ok(Value::Null)
        })
        .method("def lastElement()", |_, a| {
            let list = items_of(&a[0])?;
            list.len()
                .checked_sub(1)
                .and_then(|at| list.get(at))
                .ok_or_else(|| throw_bare(types::NO_SUCH_ELEMENT))
        })
        .method("void removeAllElements()", |_, a| {
            items_of(&a[0])?.edit(Vec::clear);
            Ok(Value::Null)
        })
        .method("boolean removeElement(def)", |vm, a| {
            let list = items_of(&a[0])?;
            let found = first_at(list, &a[1], false);
            if let Some(at) = found {
                take_out(vm, list, at)?;
            }
            Ok(Value::Bool(found.is_some()))
        })
        .method("void removeElementAt(int)", |vm, a| {
            let list = items_of(&a[0])?;
            take_out(vm, list, place(a[1].to_i32(), list.len())?).map(|_| Value::Null)
        })
        .method("void setElementAt(def, int)", |_, a| {
            set_at(&a[0], a[2].to_i32(), &a[1]).map(|_| Value::Null)
        });
}

fn install_collections(b: &mut Builder) {
    b.class(types::COLLECTIONS)
        .constant("List EMPTY_LIST", || immutable(Vec::new()))
        .constant("Map EMPTY_MAP", || Value::Map(Map::new(MapKind::Immutable)))
        .constant("Set EMPTY_SET", || Value::Map(Map::new_set(MapKind::Immutable)))
        .fixed("List emptyList()", |_, _| Ok(immutable(Vec::new())))
        .fixed("Map emptyMap()", |_, _| Ok(Value::Map(Map::new(MapKind::Immutable))))
        .fixed("Set emptySet()", |_, _| Ok(Value::Map(Map::new_set(MapKind::Immutable))))
        .fixed("SortedMap emptySortedMap()", |_, _| Ok(Value::Map(Map::sorted(false, Value::Null))))
        .fixed("NavigableMap emptyNavigableMap()", |_, _| Ok(Value::Map(Map::sorted(false, Value::Null))))
        .fixed("SortedSet emptySortedSet()", |_, _| Ok(Value::Map(Map::sorted(true, Value::Null))))
        .fixed("NavigableSet emptyNavigableSet()", |_, _| Ok(Value::Map(Map::sorted(true, Value::Null))))
        .fixed("Iterator emptyIterator()", |_, _| Ok(Cursor::value(Walk::items(Vec::new()))))
        .fixed("ListIterator emptyListIterator()", |_, _| Ok(Cursor::value(Walk::items(Vec::new()))))
        .fixed("List nCopies(int, def)", |_, a| {
            let Ok(count) = usize::try_from(a[0].to_i32()) else {
                return Err(illegal_argument(format!("List length = {}", a[0].to_i32())));
            };
            meter::reserve(count.saturating_mul(size_of::<Value>()))?;
            Ok(immutable(vec![a[1].clone(); count]))
        })
        .fixed("List singletonList(def)", |_, a| Ok(immutable(vec![a[0].clone()])))
        .fixed("Set singleton(def)", |_, a| {
            let set = Map::new_set(MapKind::Immutable);
            set.put(a[0].clone(), Value::Null);
            Ok(Value::Map(set))
        })
        .fixed("Map singletonMap(def, def)", |_, a| {
            let map = Map::new(MapKind::Immutable);
            map.put(a[0].clone(), a[1].clone());
            Ok(Value::Map(map))
        })
        .fixed("Collection unmodifiableCollection(Collection)", |vm, a| {
            Ok(immutable(elements(vm, &a[0])?.into_vec()))
        })
        .fixed("List unmodifiableList(List)", |vm, a| Ok(immutable(elements(vm, &a[0])?.into_vec())))
        .fixed("Set unmodifiableSet(Set)", |vm, a| {
            let set = Map::new_set(MapKind::Immutable);
            for item in elements(vm, &a[0])? {
                set.put(item, Value::Null);
            }
            Ok(Value::Map(set))
        })
        .fixed("Map unmodifiableMap(Map)", |vm, a| {
            let map = Map::new(MapKind::Immutable);
            for (key, value) in map::entries(vm, &a[0])? {
                map.put(key, value);
            }
            Ok(Value::Map(map))
        })
        .fixed("SortedMap unmodifiableSortedMap(SortedMap)", |_, a| Ok(a[0].clone()))
        .fixed("NavigableMap unmodifiableNavigableMap(NavigableMap)", |_, a| Ok(a[0].clone()))
        .fixed("SortedSet unmodifiableSortedSet(SortedSet)", |_, a| Ok(a[0].clone()))
        .fixed("NavigableSet unmodifiableNavigableSet(NavigableSet)", |_, a| Ok(a[0].clone()))
        .fixed("boolean addAll(Collection, def[])", |vm, a| {
            let mut changed = false;
            for item in elements(vm, &a[1])? {
                changed |= collections::add(vm, &a[0], item)?;
                vm.check()?;
            }
            Ok(Value::Bool(changed))
        })
        .fixed("boolean disjoint(Collection, Collection)", |vm, a| {
            for item in elements(vm, &a[0])? {
                if collections::contains(vm, &a[1], &item)? {
                    return Ok(Value::Bool(false));
                }
                vm.check()?;
            }
            Ok(Value::Bool(true))
        })
        .fixed("boolean replaceAll(List, def, def)", |vm, a| {
            let mut changed = false;
            for (at, item) in elements(vm, &a[0])?.iter().enumerate() {
                if item.equals(&a[1]) {
                    set_at(&a[0], at as i32, &a[2])?;
                    changed = true;
                }
            }
            Ok(Value::Bool(changed))
        })
        .fixed("def max(Collection)", |vm, a| extreme(vm, &a[0], &Value::Null, true))
        .fixed("def max(Collection, Comparator)", |vm, a| extreme(vm, &a[0], &a[1], true))
        .fixed("def min(Collection)", |vm, a| extreme(vm, &a[0], &Value::Null, false))
        .fixed("def min(Collection, Comparator)", |vm, a| extreme(vm, &a[0], &a[1], false))
        .fixed("int binarySearch(List, def)", |vm, a| binary_search(vm, &a[0], &a[1], &Value::Null))
        .fixed("int binarySearch(List, def, Comparator)", |vm, a| binary_search(vm, &a[0], &a[1], &a[2]))
        .fixed("int frequency(Collection, def)", |vm, a| {
            let items = elements(vm, &a[0])?;
            meter::work(items.len());
            Ok(Value::Int(items.iter().filter(|v| v.equals(&a[1])).count() as i32))
        })
        .fixed("int indexOfSubList(List, List)", |vm, a| sub_list(vm, a, false))
        .fixed("int lastIndexOfSubList(List, List)", |vm, a| sub_list(vm, a, true))
        .fixed("void copy(List, List)", |vm, a| {
            let from = elements(vm, &a[1])?;
            if from.len() > size(&a[0]) {
                return Err(index_out_of_bounds("Source does not fit in dest"));
            }
            for (at, item) in from.iter().enumerate() {
                set_at(&a[0], at as i32, item)?;
            }
            Ok(Value::Null)
        })
        .fixed("void fill(List, def)", |_, a| {
            for at in 0..size(&a[0]) {
                set_at(&a[0], at as i32, &a[1])?;
            }
            Ok(Value::Null)
        })
        .fixed("void reverse(List)", |_, a| rearrange(&a[0], |items| items.reverse()))
        .fixed("void rotate(List, int)", |_, a| {
            let by = a[1].to_i64();
            rearrange(&a[0], |items| {
                let len = items.len().max(1) as i64;
                items.rotate_right(by.rem_euclid(len) as usize);
            })
        })
        .fixed("void shuffle(List)", |_, a| {
            let random = super::random::Random::fresh();
            shuffle(&a[0], |below| random.below(below))
        })
        .fixed("void shuffle(List, Random)", |_, a| {
            super::random::draw(&a[1], 1)?;
            shuffle(&a[0], |below| super::random::draw(&a[1], below).unwrap_or(0))
        })
        .fixed("void sort(List)", |vm, a| sort_in_place(vm, &a[0], &Value::Null))
        .fixed("void sort(List, Comparator)", |vm, a| sort_in_place(vm, &a[0], &a[1]))
        .fixed("void swap(List, int, int)", |_, a| {
            let len = size(&a[0]);
            let (i, j) = (place(a[1].to_i32(), len)?, place(a[2].to_i32(), len)?);
            rearrange(&a[0], |items| items.swap(i, j))
        })
        .fixed("Comparator reverseOrder()", |_, _| Ok(super::functions::reverse_order()))
        .fixed("Comparator reverseOrder(Comparator)", |_, a| Ok(super::functions::reversed(&a[0])));
    b.class(types::MAP)
        .method("Set keySet()", |_, a| Ok(view(&a[0], crate::walk::Part::Key)))
        .method("Collection values()", |_, a| Ok(view(&a[0], crate::walk::Part::Value)))
        .method("Set entrySet()", |_, a| Ok(view(&a[0], crate::walk::Part::Entry)));
}

fn view(map: &Value, part: crate::walk::Part) -> Value {
    match map {
        Value::Map(map) => View::value(map, part),
        // `doc` cannot list its fields.
        _ => immutable(Vec::new()),
    }
}

fn rearrange(on: &Value, change: impl FnOnce(&mut Vec<Value>)) -> Result {
    let list = items_of(on)?;
    list.may_change()?;
    meter::work(list.len() / 8);
    list.edit(change);
    Ok(Value::Null)
}

fn shuffle(on: &Value, mut below: impl FnMut(i32) -> i32) -> Result {
    rearrange(on, |items| {
        for at in (1..items.len()).rev() {
            let other = below(at as i32 + 1) as usize;
            items.swap(at, other.min(at));
        }
    })
}

fn binary_search(vm: &mut Vm, list: &Value, item: &Value, by: &Value) -> Result {
    let items = elements(vm, list)?;
    let (mut low, mut high) = (0, items.len());
    while low < high {
        let middle = (low + high) / 2;
        match order(vm, by, &items[middle], item)? {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => return Ok(Value::Int(middle as i32)),
        }
    }
    Ok(Value::Int(-(low as i32) - 1))
}

fn sub_list(vm: &mut Vm, args: &[Value], last: bool) -> Result {
    let (all, part) = (elements(vm, &args[0])?, elements(vm, &args[1])?);
    let mut found = -1;
    for at in 0..(all.len() + 1).saturating_sub(part.len()) {
        let same = all[at..].iter().zip(part.iter()).all(|(a, b)| {
            meter::work(1);
            a.equals(b)
        });
        if same {
            found = at as i32;
            if !last {
                break;
            }
        }
        vm.check()?;
    }
    Ok(Value::Int(found))
}

// Arrays inside arrays, which `toString` and `equals` do not look into.

fn deep_show(value: &Value, out: &mut crate::text::Out) -> Result<()> {
    match value {
        Value::List(list) if list.is_array() => out.nested(|out| {
            out.push("[")?;
            for (i, item) in list.to_vec().iter().enumerate() {
                if i > 0 {
                    out.push(", ")?;
                }
                deep_show(item, out)?;
            }
            out.push("]")
        }),
        _ => value.show(out),
    }
}

pub(crate) fn deep_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::List(x), Value::List(y)) if x.is_array() && y.is_array() => {
            let Ok(_depth) = meter::descend(1) else { return false };
            let (x, y) = (x.to_vec(), y.to_vec());
            x.len() == y.len()
                && !meter::exhausted()
                && x.iter().zip(y.iter()).all(|(a, b)| deep_equals(a, b))
        }
        _ => a.equals(b),
    }
}

fn deep_hash(value: &Value) -> i32 {
    match value {
        Value::List(list) if list.is_array() => {
            let Ok(_depth) = meter::descend(1) else { return 0 };
            if meter::exhausted() {
                return 0;
            }
            list.to_vec().iter().fold(1i32, |h, v| h.wrapping_mul(31).wrapping_add(deep_hash(v)))
        }
        _ => value.hash_code(),
    }
}
