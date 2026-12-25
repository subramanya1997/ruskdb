//! Maps and sets.
//!
//! Scripts print maps and turn them into JSON, so the order of entries shows.
//! Java's `HashMap` goes through its buckets; to give the same order, the
//! bucket each key would be in is worked out when somebody iterates. Lookups
//! do not use Java's hash codes: anybody can make up strings that collide.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasher, BuildHasherDefault, Hash, Hasher, RandomState};
use std::rc::Rc;

use crate::error::Result;
use crate::meter::{self, Charged};
use crate::text::Out;
use crate::types::{self, ClassId};
use crate::value::{Held, Value, double_bits};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapKind {
    Hash,
    Linked,
    /// Sorted, by a comparator or the natural order of its keys.
    Tree,
    Immutable,
    /// The `ctx` of an update or pipeline, whose first level has rules.
    Context,
    /// Part of the document in the condition of a processor.
    Frozen,
}

pub(crate) struct Map {
    pub kind: MapKind,
    /// A set is a map whose values nobody sees.
    pub set: bool,
    pub comparator: Option<Held>,
    table: RefCell<Table>,
    changes: Cell<u32>,
    pub tracked: Cell<bool>,
}

#[derive(Default)]
struct Table {
    /// Entries in the order they came, or sorted. Removed ones leave a gap,
    /// except in sorted maps.
    slots: Vec<Option<(Value, Value)>>,
    /// Where keys are, once there are too many to look through.
    index: Option<Index>,
    len: usize,
    /// Buckets Java's table would have by now.
    buckets: u32,
    order: Option<Rc<[u32]>>,
    charged: usize,
}

/// Up to this many slots are looked through one by one.
const SMALL: usize = 8;
/// What one entry takes, with its share of the index.
const ENTRY: usize = 80;

/// A key with its hash, worked out before the table is touched: a key may
/// contain the very map it is put into.
struct Key {
    hash: u64,
    value: Value,
}

thread_local! {
    static HASHER: RandomState = RandomState::new();
}

impl Key {
    fn new(value: &Value) -> Key {
        let hash = HASHER.with(|hasher| match value {
            Value::Str(text) => {
                meter::work(text.as_str().len() / 32);
                hasher.hash_one(text.as_str())
            }
            Value::Int(v) => hasher.hash_one((1u8, *v as i64)),
            Value::Long(v) => hasher.hash_one((2u8, *v)),
            Value::Double(v) => hasher.hash_one((3u8, double_bits(*v))),
            other => hasher.hash_one(other.hash_code()),
        });
        Key { hash, value: value.clone() }
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.value.equals(&other.value)
    }
}

impl Eq for Key {}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

/// Passes on the hash a key already has.
#[derive(Default)]
struct Ready(u64);

impl Hasher for Ready {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, _: &[u8]) {}

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

type Index = HashMap<Key, u32, BuildHasherDefault<Ready>>;

impl Table {
    fn find(&self, key: &Value) -> Option<usize> {
        match &self.index {
            Some(index) => index.get(&Key::new(key)).map(|at| *at as usize),
            None => self.slots.iter().position(|s| matches!(s, Some((k, _)) if k.equals(key))),
        }
    }

    fn recharge(&mut self) {
        let now = self.slots.capacity() * ENTRY + ENTRY;
        if now > self.charged {
            meter::alloc(now - self.charged)
        } else {
            meter::free(self.charged - now)
        }
        self.charged = now;
    }
}

impl Map {
    pub fn new(kind: MapKind) -> Rc<Map> {
        Rc::new(Self::build(kind, false, None))
    }

    pub fn new_set(kind: MapKind) -> Rc<Map> {
        Rc::new(Self::build(kind, true, None))
    }

    pub fn sorted(set: bool, comparator: Value) -> Rc<Map> {
        let map =
            Rc::new(Self::build(MapKind::Tree, set, (!comparator.is_null()).then_some(Held(comparator))));
        if map.comparator.is_some() {
            crate::cycles::track_map(&map);
        }
        map
    }

    fn build(kind: MapKind, set: bool, comparator: Option<Held>) -> Map {
        let mut table = Table { buckets: 16, ..Table::default() };
        table.recharge();
        Map {
            kind,
            set,
            comparator,
            table: RefCell::new(table),
            changes: Cell::new(0),
            tracked: Cell::new(false),
        }
    }

    /// The size Java gives a table that is made as a copy.
    pub fn sized_for(self: Rc<Self>, len: usize) -> Rc<Self> {
        let wanted = (len as f64 / 0.75).ceil() as u32;
        self.table.borrow_mut().buckets = wanted.max(1).next_power_of_two();
        self
    }

    pub fn class(&self) -> ClassId {
        match (self.set, self.kind) {
            (false, MapKind::Hash) => types::HASH_MAP,
            (false, MapKind::Linked) => types::LINKED_HASH_MAP,
            (false, MapKind::Tree) => types::TREE_MAP,
            (false, MapKind::Immutable) => types::IMMUTABLE_MAP,
            (false, MapKind::Context) => types::CONTEXT_MAP,
            (false, MapKind::Frozen) => types::LINKED_HASH_MAP,
            (true, MapKind::Hash) => types::HASH_SET,
            (true, MapKind::Tree) => types::TREE_SET,
            (true, MapKind::Immutable) => types::IMMUTABLE_SET,
            (true, _) => types::LINKED_HASH_SET,
        }
    }

    pub fn is_tree(&self) -> bool {
        self.kind == MapKind::Tree
    }

    pub fn len(&self) -> usize {
        self.table.try_borrow().map_or(0, |table| table.len)
    }

    pub fn changes(&self) -> u32 {
        self.changes.get()
    }

    fn changed(&self) {
        self.changes.set(self.changes.get().wrapping_add(1));
    }

    // Maps that are not sorted.

    pub fn get(&self, key: &Value) -> Option<Value> {
        let table = self.table.borrow();
        let at = table.find(key)?;
        table.slots.get(at)?.as_ref().map(|(_, v)| v.clone())
    }

    pub fn get_str(&self, key: &str) -> Option<Value> {
        let table = self.table.borrow();
        if table.index.is_none() {
            let found =
                table.slots.iter().flatten().find(|(k, _)| matches!(k, Value::Str(k) if k.as_str() == key));
            return found.map(|(_, v)| v.clone());
        }
        drop(table);
        self.get(&Value::str(key))
    }

    pub fn contains(&self, key: &Value) -> bool {
        self.table.borrow().find(key).is_some()
    }

    /// Puts an entry in, and returns the value it replaces.
    pub fn put(self: &Rc<Self>, key: Value, value: Value) -> Option<Value> {
        if key.may_refer() || value.may_refer() {
            crate::cycles::track_map(self);
        }
        let found = self.table.borrow().find(&key);
        let hashed = Key::new(&key);
        let mut table = self.table.borrow_mut();
        if let Some(at) = found {
            let slot = table.slots.get_mut(at)?.as_mut()?;
            return Some(std::mem::replace(&mut slot.1, value));
        }
        let at = table.slots.len();
        if let Some(index) = &mut table.index {
            index.insert(hashed, at as u32);
        }
        table.slots.push(Some((key, value)));
        table.len += 1;
        table.order = None;
        if table.len as u64 > table.buckets as u64 * 3 / 4 {
            table.buckets = table.buckets.saturating_mul(2);
        }
        let crowded = table.index.is_none() && table.slots.len() > SMALL;
        table.recharge();
        drop(table);
        if crowded {
            self.reindex();
        }
        self.changed();
        None
    }

    /// Closes the gaps, and looks keys up by hash from a certain size on.
    fn reindex(&self) {
        self.table.borrow_mut().slots.retain(Option::is_some);
        let table = self.table.borrow();
        let keys = table.slots.iter().flatten().enumerate();
        let index =
            (table.slots.len() > SMALL).then(|| keys.map(|(at, (k, _))| (Key::new(k), at as u32)).collect());
        drop(table);
        let mut table = self.table.borrow_mut();
        table.index = index;
        table.order = None;
    }

    pub fn put_str(self: &Rc<Self>, key: &str, value: Value) {
        self.put(Value::str(key), value);
    }

    pub fn remove(&self, key: &Value) -> Option<Value> {
        let found = self.table.borrow().find(key)?;
        self.remove_slot(found)
    }

    /// Removes the entry in a slot, as given out by `order`.
    pub fn remove_slot(&self, at: usize) -> Option<Value> {
        let hashed = self.at(at).map(|(key, _)| Key::new(&key))?;
        let mut table = self.table.borrow_mut();
        let (key, value) = if self.is_tree() {
            meter::work(table.slots.len() / 16);
            if at >= table.slots.len() {
                return None;
            }
            table.slots.remove(at)?
        } else {
            table.slots.get_mut(at)?.take()?
        };
        table.len -= 1;
        table.order = None;
        if let Some(index) = &mut table.index {
            index.remove(&hashed);
        }
        // Close the gaps once they outweigh the entries.
        let sparse = !self.is_tree() && table.slots.len() > SMALL && table.len < table.slots.len() / 2;
        drop(table);
        if sparse {
            self.reindex();
        }
        self.changed();
        drop(key);
        Some(value)
    }

    pub fn clear(&self) {
        let old = {
            let mut table = self.table.borrow_mut();
            table.index = None;
            table.order = None;
            table.len = 0;
            let old = std::mem::take(&mut table.slots);
            table.recharge();
            old
        };
        self.changed();
        drop(old);
    }

    // Sorted maps. Finding a place needs the comparator, which may be a
    // function of the script, so that is up to the caller.

    /// Puts an entry into a slot of a sorted map, moving up those after it.
    pub fn insert_slot(self: &Rc<Self>, at: usize, key: Value, value: Value) {
        if key.may_refer() || value.may_refer() {
            crate::cycles::track_map(self);
        }
        let mut table = self.table.borrow_mut();
        meter::work(table.slots.len() / 16);
        let at = at.min(table.slots.len());
        table.slots.insert(at, Some((key, value)));
        table.len += 1;
        table.recharge();
        drop(table);
        self.changed();
    }

    // Reading by slot.

    /// The slots in the order Java would go through them.
    pub fn order(&self) -> Rc<[u32]> {
        let table = self.table.borrow();
        if let Some(order) = &table.order {
            return order.clone();
        }
        let used = table.slots.iter().enumerate().filter(|(_, s)| s.is_some()).map(|(at, _)| at as u32);
        let order: Rc<[u32]> = if self.kind == MapKind::Hash {
            let mask = table.buckets - 1;
            let mut placed: Vec<(u32, u32)> = used.map(|at| (table.bucket(at, mask), at)).collect();
            placed.sort_unstable();
            placed.into_iter().map(|(_, at)| at).collect()
        } else {
            used.collect()
        };
        meter::work(order.len());
        drop(table);
        // Sorted maps are changed in place, so their order is not kept.
        if !self.is_tree() {
            self.table.borrow_mut().order = Some(order.clone());
        }
        order
    }

    pub fn at(&self, slot: usize) -> Option<(Value, Value)> {
        self.table.borrow().slots.get(slot)?.clone()
    }

    pub fn set_at(self: &Rc<Self>, slot: usize, value: Value) -> Option<Value> {
        if value.may_refer() {
            crate::cycles::track_map(self);
        }
        let mut table = self.table.borrow_mut();
        let entry = table.slots.get_mut(slot)?.as_mut()?;
        Some(std::mem::replace(&mut entry.1, value))
    }

    /// Goes through the entries in no particular order. The closure must not
    /// call scripts. A map that is just being changed shows nothing.
    pub fn each(&self, mut visit: impl FnMut(&Value, &Value)) {
        let Ok(table) = self.table.try_borrow() else { return };
        for (key, value) in table.slots.iter().flatten() {
            visit(key, value);
        }
    }

    /// Copies of the entries, in order.
    pub fn entries(&self) -> Charged<(Value, Value)> {
        Charged::new(self.order().iter().filter_map(|at| self.at(*at as usize)).collect())
    }

    /// Forgets the entries, which ends any circle of references through here.
    pub fn take(&self) -> Vec<Value> {
        let Ok(mut table) = self.table.try_borrow_mut() else { return Vec::new() };
        table.index = None;
        table.order = None;
        table.len = 0;
        std::mem::take(&mut table.slots).into_iter().flatten().flat_map(|(k, v)| [k, v]).collect()
    }

    pub fn equals(&self, other: &Map) -> bool {
        self.set == other.set
            && self.len() == other.len()
            && self.table.try_borrow().is_ok_and(|table| {
                table.slots.iter().flatten().all(|(k, v)| {
                    meter::work(1);
                    !meter::exhausted() && other.find_any(k).is_some_and(|o| v.equals(&o))
                })
            })
    }

    /// Looks a key up without the comparator: sorted maps are gone through.
    fn find_any(&self, key: &Value) -> Option<Value> {
        let table = self.table.try_borrow().ok()?;
        meter::work(if self.is_tree() { table.len } else { 1 });
        table.slots.get(table.find(key)?)?.as_ref().map(|(_, v)| v.clone())
    }

    pub fn hash_code(&self) -> i32 {
        let mut sum = 0i32;
        self.each(|k, v| {
            meter::work(1);
            let entry = if self.set { k.hash_code() } else { k.hash_code() ^ v.hash_code() };
            sum = sum.wrapping_add(entry);
        });
        sum
    }

    pub fn show(self: &Rc<Self>, out: &mut Out) -> Result<()> {
        let part = |out: &mut Out, value: &Value| match value {
            Value::Map(inner) if Rc::ptr_eq(inner, self) => {
                out.push(if self.set { "(this Collection)" } else { "(this Map)" })
            }
            _ => value.show(out),
        };
        out.push(if self.set { "[" } else { "{" })?;
        for (i, (key, value)) in self.entries().iter().enumerate() {
            if i > 0 {
                out.push(", ")?;
            }
            part(out, key)?;
            if !self.set {
                out.push("=")?;
                part(out, value)?;
            }
        }
        out.push(if self.set { "]" } else { "}" })
    }
}

impl Table {
    /// The bucket a key is in: Java folds the upper half of the hash code in.
    fn bucket(&self, slot: u32, mask: u32) -> u32 {
        let Some(Some((key, _))) = self.slots.get(slot as usize) else { return 0 };
        let hash = key.hash_code() as u32;
        (hash ^ (hash >> 16)) & mask
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        let table = self.table.get_mut();
        meter::free(table.charged);
        table.index = None;
        crate::cycles::bury(std::mem::take(&mut table.slots).into_iter().flatten().flat_map(|(k, v)| [k, v]));
    }
}
