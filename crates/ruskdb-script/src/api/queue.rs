//! `Queue`, `Deque`, `Stack` and `PriorityQueue`.

use std::rc::Rc;

use super::list::{first_at, items_of, take_out};
use super::{Builder, collections};
use crate::error::{Result, throw_bare};
use crate::meter;
use crate::types;
use crate::value::{List, ListKind, Value};
use crate::vm::{Vm, order};

/// Adds to a priority queue. Its elements are a binary heap laid out as in
/// Java, as going through them shows the layout.
pub(crate) fn offer(vm: &mut Vm, queue: &Rc<List>, item: Value) -> Result<()> {
    if item.is_null() {
        return Err(throw_bare(types::NULL_POINTER));
    }
    queue.push(item.clone())?;
    sift_up(vm, queue, queue.len() - 1, item)
}

fn sift_up(vm: &mut Vm, queue: &Rc<List>, mut at: usize, item: Value) -> Result<()> {
    let by = queue.comparator();
    while at > 0 {
        let parent = (at - 1) / 2;
        let above = queue.get(parent).unwrap_or_default();
        if order(vm, &by, &item, &above)?.is_ge() {
            break;
        }
        queue.set(at, above);
        at = parent;
    }
    queue.set(at, item);
    Ok(())
}

fn sift_down(vm: &mut Vm, queue: &Rc<List>, mut at: usize, item: Value) -> Result<()> {
    let (by, len) = (queue.comparator(), queue.len());
    while at < len / 2 {
        let mut child = 2 * at + 1;
        let mut below = queue.get(child).unwrap_or_default();
        if let Some(right) = queue.get(child + 1)
            && order(vm, &by, &below, &right)?.is_gt()
        {
            (child, below) = (child + 1, right);
        }
        if order(vm, &by, &item, &below)?.is_le() {
            break;
        }
        queue.set(at, below);
        at = child;
    }
    queue.set(at, item);
    Ok(())
}

/// Removes an element of a priority queue and closes the gap.
pub(crate) fn remove_at(vm: &mut Vm, queue: &Rc<List>, at: usize) -> Result {
    let gone = queue.get(at).unwrap_or_default();
    let Some(last) = queue.edit(Vec::pop) else { return Ok(gone) };
    if at < queue.len() {
        sift_down(vm, queue, at, last.clone())?;
        if queue.get(at).is_some_and(|now| now.same(&last)) {
            sift_up(vm, queue, at, last)?;
        }
    }
    Ok(gone)
}

/// Which end of a queue.
#[derive(Clone, Copy, PartialEq)]
enum End {
    First,
    Last,
}

/// Looks at one end, and takes the element out if asked to. `None` if empty.
fn end(vm: &mut Vm, on: &Value, end: End, take: bool) -> Result<Option<Value>> {
    let list = items_of(on)?;
    let Some(last) = list.len().checked_sub(1) else { return Ok(None) };
    let at = if end == End::First { 0 } else { last };
    if take { take_out(vm, list, at).map(Some) } else { Ok(list.get(at)) }
}

fn required(found: Option<Value>, missing: types::ClassId) -> Result {
    found.ok_or_else(|| throw_bare(missing))
}

fn insert(vm: &mut Vm, on: &Value, at: End, item: Value) -> Result {
    let list = items_of(on)?;
    if at == End::Last || list.kind == ListKind::PriorityQueue {
        return collections::add(vm, on, item).map(|_| Value::Null);
    }
    if list.kind == ListKind::ArrayDeque && item.is_null() {
        return Err(throw_bare(types::NULL_POINTER));
    }
    list.extend(0, vec![item])?;
    Ok(Value::Null)
}

fn remove_occurrence(vm: &mut Vm, on: &Value, item: &Value, from: End) -> Result {
    let list = items_of(on)?;
    let found = list.with(|items| {
        meter::work(items.len());
        match from {
            End::First => items.iter().position(|v| v.equals(item)),
            End::Last => items.iter().rposition(|v| v.equals(item)),
        }
    });
    if let Some(at) = found {
        take_out(vm, list, at)?;
    }
    Ok(Value::Bool(found.is_some()))
}

fn copy(vm: &mut Vm, from: &Value, kind: ListKind) -> Result {
    let list = List::new(kind, Vec::new());
    for item in collections::elements(vm, from)? {
        collections::add(vm, &Value::List(list.clone()), item)?;
    }
    Ok(Value::List(list))
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::QUEUE)
        .method("def element()", |vm, a| required(end(vm, &a[0], End::First, false)?, types::NO_SUCH_ELEMENT))
        .method("boolean offer(def)", |vm, a| collections::add(vm, &a[0], a[1].clone()).map(Value::Bool))
        .method("def peek()", |vm, a| Ok(end(vm, &a[0], End::First, false)?.unwrap_or_default()))
        .method("def poll()", |vm, a| Ok(end(vm, &a[0], End::First, true)?.unwrap_or_default()))
        .method("def remove()", |vm, a| required(end(vm, &a[0], End::First, true)?, types::NO_SUCH_ELEMENT));
    b.class(types::DEQUE)
        .method("void addFirst(def)", |vm, a| insert(vm, &a[0], End::First, a[1].clone()))
        .method("void addLast(def)", |vm, a| insert(vm, &a[0], End::Last, a[1].clone()))
        .method("Iterator descendingIterator()", |vm, a| {
            let mut items = collections::elements(vm, &a[0])?.into_vec();
            items.reverse();
            Ok(crate::walk::Cursor::value(crate::walk::Walk::items(items)))
        })
        .method("def getFirst()", |vm, a| {
            required(end(vm, &a[0], End::First, false)?, types::NO_SUCH_ELEMENT)
        })
        .method("def getLast()", |vm, a| required(end(vm, &a[0], End::Last, false)?, types::NO_SUCH_ELEMENT))
        .method("boolean offerFirst(def)", |vm, a| {
            insert(vm, &a[0], End::First, a[1].clone())?;
            Ok(Value::Bool(true))
        })
        .method("boolean offerLast(def)", |vm, a| {
            insert(vm, &a[0], End::Last, a[1].clone())?;
            Ok(Value::Bool(true))
        })
        .method("def peekFirst()", |vm, a| Ok(end(vm, &a[0], End::First, false)?.unwrap_or_default()))
        .method("def peekLast()", |vm, a| Ok(end(vm, &a[0], End::Last, false)?.unwrap_or_default()))
        .method("def pollFirst()", |vm, a| Ok(end(vm, &a[0], End::First, true)?.unwrap_or_default()))
        .method("def pollLast()", |vm, a| Ok(end(vm, &a[0], End::Last, true)?.unwrap_or_default()))
        .method("def pop()", |vm, a| required(end(vm, &a[0], End::First, true)?, types::NO_SUCH_ELEMENT))
        .method("void push(def)", |vm, a| insert(vm, &a[0], End::First, a[1].clone()))
        .method("def removeFirst()", |vm, a| {
            required(end(vm, &a[0], End::First, true)?, types::NO_SUCH_ELEMENT)
        })
        .method("boolean removeFirstOccurrence(def)", |vm, a| remove_occurrence(vm, &a[0], &a[1], End::First))
        .method("def removeLast()", |vm, a| {
            required(end(vm, &a[0], End::Last, true)?, types::NO_SUCH_ELEMENT)
        })
        .method("boolean removeLastOccurrence(def)", |vm, a| remove_occurrence(vm, &a[0], &a[1], End::Last));
    b.class(types::STACK)
        .create("()", |_, _| Ok(Value::List(List::new(ListKind::Stack, Vec::new()))))
        .method("boolean empty()", |_, a| Ok(Value::Bool(collections::size(&a[0]) == 0)))
        .method("def peek()", |vm, a| required(end(vm, &a[0], End::Last, false)?, types::EMPTY_STACK))
        .method("def pop()", |vm, a| required(end(vm, &a[0], End::Last, true)?, types::EMPTY_STACK))
        .method("def push(def)", |vm, a| {
            collections::add(vm, &a[0], a[1].clone())?;
            Ok(a[1].clone())
        })
        .method("int search(def)", |_, a| {
            let list = items_of(&a[0])?;
            let found = first_at(list, &a[1], true);
            Ok(Value::Int(found.map_or(-1, |at| (list.len() - at) as i32)))
        });
    b.class(types::ARRAY_DEQUE)
        .create("()", |_, _| Ok(Value::List(List::new(ListKind::ArrayDeque, Vec::new()))))
        .create("(Collection)", |vm, a| copy(vm, &a[0], ListKind::ArrayDeque))
        .method("ArrayDeque clone()", |vm, a| copy(vm, &a[0], ListKind::ArrayDeque));
    b.class(types::PRIORITY_QUEUE)
        .create("()", |_, _| Ok(Value::List(List::new(ListKind::PriorityQueue, Vec::new()))))
        .create("(Comparator)", |_, a| Ok(Value::List(List::sorted_by(a[0].clone()))));
}
