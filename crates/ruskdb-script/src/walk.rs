//! Going through the elements of something, one at a time.

use std::cell::RefCell;
use std::rc::Rc;

use crate::error::{Result, illegal_argument, null_pointer, throw_bare};
use crate::map::Map;
use crate::meter::{self, Charged};
use crate::types::{self, ClassId};
use crate::value::{List, ListKind, Object, Value};
use crate::vm::Vm;

/// What an iterator gives out for each entry of a map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Key,
    Value,
    Entry,
}

pub(crate) enum Walk {
    /// Notices when the list changes under it, as Java does.
    List {
        list: Rc<List>,
        at: usize,
        changes: u32,
        last: Option<usize>,
    },
    Map {
        map: Rc<Map>,
        order: Rc<[u32]>,
        at: usize,
        changes: u32,
        part: Part,
        last: Option<Value>,
    },
    Items(Charged<Value>),
}

impl Walk {
    pub fn over(vm: &mut Vm, collection: &Value) -> Result<Walk> {
        match collection {
            Value::List(list) => {
                Ok(Walk::List { list: list.clone(), at: 0, changes: list.changes(), last: None })
            }
            Value::Map(map) if map.set => Ok(Walk::map(map, Part::Key)),
            Value::Null => {
                Err(null_pointer("cannot access method/field [iterator] from a null def reference"))
            }
            Value::Obj(_) => match crate::api::parts(vm, collection)? {
                Some(walk) => Ok(walk),
                None => Err(not_iterable(collection)),
            },
            _ => Err(not_iterable(collection)),
        }
    }

    pub fn map(map: &Rc<Map>, part: Part) -> Walk {
        Walk::Map { map: map.clone(), order: map.order(), at: 0, changes: map.changes(), part, last: None }
    }

    pub fn items(items: Vec<Value>) -> Walk {
        Walk::Items(Charged::new(items))
    }

    pub fn has_next(&self) -> bool {
        match self {
            Walk::List { list, at, .. } => *at != list.len(),
            Walk::Map { order, at, .. } => *at < order.len(),
            Walk::Items(items) => !items.is_empty(),
        }
    }

    pub fn next(&mut self) -> Result<Option<Value>> {
        if !self.has_next() {
            return Ok(None);
        }
        Ok(match self {
            Walk::List { list, at, changes, last } => {
                if *changes != list.changes() {
                    return Err(throw_bare(types::CONCURRENT_MODIFICATION));
                }
                let item = list.get(*at);
                *last = Some(*at);
                *at += 1;
                item
            }
            Walk::Map { map, order, at, changes, part, last } => {
                if *changes != map.changes() {
                    return Err(throw_bare(types::CONCURRENT_MODIFICATION));
                }
                let entry = map.at(order[*at] as usize);
                *at += 1;
                entry.map(|(key, value)| {
                    *last = Some(key.clone());
                    match part {
                        Part::Key => key,
                        Part::Value => value,
                        Part::Entry => entry_of(map, key, value),
                    }
                })
            }
            Walk::Items(items) => items.next(),
        })
    }

    /// `Iterator.remove`: takes out what `next` returned last.
    pub fn remove(&mut self) -> Result<()> {
        match self {
            Walk::List { list, at, changes, last } => {
                let Some(place) = last.take() else { return Err(throw_bare(types::ILLEGAL_STATE)) };
                crate::api::may_resize(list)?;
                list.edit(|items| {
                    if place < items.len() {
                        items.remove(place);
                    }
                });
                *at = place;
                *changes = list.changes();
                Ok(())
            }
            Walk::Map { map, changes, last, .. } => {
                let Some(key) = last.take() else { return Err(throw_bare(types::ILLEGAL_STATE)) };
                crate::api::map::may_change(map)?;
                map.remove(&key);
                *changes = map.changes();
                Ok(())
            }
            _ => Err(throw_bare(types::UNSUPPORTED)),
        }
    }

    /// Everything that is left.
    pub fn rest(mut self, vm: &mut Vm) -> Result<Charged<Value>> {
        if let Walk::Items(items) = self {
            return Ok(items);
        }
        let all = List::new(ListKind::ArrayList, Vec::new());
        while let Some(item) = self.next()? {
            all.push(item)?;
            meter::work(1);
            vm.check()?;
        }
        Ok(Charged::new(all.take()))
    }
}

fn not_iterable(value: &Value) -> crate::error::Thrown {
    illegal_argument(format!("Cannot iterate over [{}]", value.class_name()))
}

/// An iterator scripts can hold.
pub(crate) struct Cursor(pub RefCell<Walk>);

impl Cursor {
    pub fn value(walk: Walk) -> Value {
        Value::obj(Cursor(RefCell::new(walk)))
    }
}

impl Object for Cursor {
    fn class(&self) -> ClassId {
        types::LIST_ITERATOR
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        let Ok(walk) = self.0.try_borrow() else { return };
        match &*walk {
            Walk::List { list, .. } => visit(&Value::List(list.clone())),
            Walk::Map { map, last, .. } => {
                visit(&Value::Map(map.clone()));
                last.iter().for_each(visit);
            }
            Walk::Items(items) => items.iter().for_each(visit),
        }
    }
}

/// What is left of a collection to go through, as `spliterator()` gives it.
pub(crate) struct Rest(pub RefCell<std::vec::IntoIter<Value>>);

impl Object for Rest {
    fn class(&self) -> ClassId {
        types::SPLITERATOR
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        self.0.borrow().as_slice().iter().for_each(visit);
    }
}

/// An entry of a map, or one made by the script.
pub(crate) struct Entry {
    pub map: Option<Rc<Map>>,
    pub class: ClassId,
    pub key: Value,
    pub value: RefCell<Value>,
}

pub(crate) fn entry_of(map: &Rc<Map>, key: Value, value: Value) -> Value {
    Value::obj(Entry { map: Some(map.clone()), class: types::MAP_NODE, key, value: RefCell::new(value) })
}

impl Entry {
    pub fn value(&self) -> Value {
        self.value.borrow().clone()
    }
}

impl Object for Entry {
    fn class(&self) -> ClassId {
        self.class
    }

    fn show(&self, out: &mut crate::text::Out) -> Result<()> {
        self.key.show(out)?;
        out.push("=")?;
        self.value().show(out)
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Entry>().is_some_and(|o| self.key.equals(&o.key) && self.value().equals(&o.value()))
    }

    fn hash_code(&self) -> i32 {
        self.key.hash_code() ^ self.value().hash_code()
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        visit(&self.key);
        if let Ok(value) = self.value.try_borrow() {
            visit(&value);
        }
        if let Some(map) = &self.map {
            visit(&Value::Map(map.clone()));
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let parts = [std::mem::take(&mut self.key), self.value.take()];
        crate::cycles::bury(parts.into_iter());
    }
}
