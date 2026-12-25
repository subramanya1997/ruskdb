//! Values as scripts see them. They live on one thread, for one run or as
//! long as the environment that owns them.

use std::any::Any;
use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Ordering;
use std::rc::Rc;

use crate::error::{Result, class_cast, null_pointer, throw_bare};
use crate::map::Map;
use crate::meter::{self, Charged};
use crate::ops;
use crate::text::{Out, java_double, java_float};
use crate::types::{self, Base, ClassId, Ty, ty};

#[derive(Clone, Default)]
pub(crate) enum Value {
    #[default]
    Null,
    Bool(bool),
    Byte(i8),
    Short(i16),
    /// One UTF-16 unit, as in Java.
    Char(u16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Str(Rc<Text>),
    /// Lists, queues and arrays.
    List(Rc<List>),
    /// Maps and sets.
    Map(Rc<Map>),
    /// Everything else. The box keeps a value two words wide.
    Obj(Rc<Boxed>),
}

/// An object, with the memory it is charged for.
pub(crate) struct Boxed {
    object: Box<dyn Object>,
    charged: usize,
}

impl std::ops::Deref for Boxed {
    type Target = dyn Object;

    fn deref(&self) -> &Self::Target {
        &*self.object
    }
}

impl Drop for Boxed {
    fn drop(&mut self) {
        meter::free(self.charged);
    }
}

/// Anything that is not a number, string or collection.
pub(crate) trait Object: Any {
    fn class(&self) -> ClassId;

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(self.class().name())
    }

    fn equals(&self, _other: &Value) -> bool {
        false
    }

    fn hash_code(&self) -> i32 {
        0
    }

    /// `compareTo`, for classes that have an order.
    fn compare(&self, _other: &Value) -> Option<Ordering> {
        None
    }

    /// Shows every value the object holds on to.
    fn refers(&self, _visit: &mut dyn FnMut(&Value)) {}
}

/// A string. Java counts strings in UTF-16 units; for ASCII these are bytes,
/// for the rest they are laid out when first asked for by position.
pub(crate) struct Text {
    text: Box<str>,
    ascii: bool,
    units: OnceCell<Box<[u16]>>,
}

const OVERHEAD: usize = 48;

impl Text {
    pub fn new(text: impl Into<Box<str>>) -> Rc<Text> {
        let text = text.into();
        meter::alloc(text.len() + OVERHEAD);
        Rc::new(Text { ascii: text.is_ascii(), text, units: OnceCell::new() })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_ascii(&self) -> bool {
        self.ascii
    }

    fn units(&self) -> &[u16] {
        self.units.get_or_init(|| {
            let units: Box<[u16]> = self.text.encode_utf16().collect();
            meter::alloc(units.len() * 2);
            units
        })
    }

    /// Length in UTF-16 units.
    pub fn len(&self) -> usize {
        if self.ascii { self.text.len() } else { self.units().len() }
    }

    pub fn unit(&self, at: usize) -> Option<u16> {
        if self.ascii {
            self.text.as_bytes().get(at).map(|b| *b as u16)
        } else {
            self.units().get(at).copied()
        }
    }

    /// The part between two positions, which must be in order and in range.
    pub fn slice(&self, from: usize, to: usize) -> std::borrow::Cow<'_, str> {
        if self.ascii {
            self.text.get(from..to).unwrap_or_default().into()
        } else {
            String::from_utf16_lossy(self.units().get(from..to).unwrap_or_default()).into()
        }
    }

    /// Byte offset of a position in UTF-16 units, at most the length.
    pub fn byte_of(&self, unit: usize) -> usize {
        if self.ascii {
            return unit.min(self.text.len());
        }
        let mut units = 0;
        for (at, c) in self.text.char_indices() {
            if units >= unit {
                return at;
            }
            units += c.len_utf16();
        }
        self.text.len()
    }

    /// Position in UTF-16 units of a byte offset.
    pub fn unit_of(&self, byte: usize) -> usize {
        if self.ascii { byte } else { self.text[..byte].chars().map(char::len_utf16).sum() }
    }

    pub fn hash_code(&self) -> i32 {
        let step = |h: i32, unit: u16| h.wrapping_mul(31).wrapping_add(unit as i32);
        if self.ascii {
            self.text.bytes().fold(0, |h, b| step(h, b as u16))
        } else {
            self.units().iter().fold(0, |h, u| step(h, *u))
        }
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        meter::free(self.text.len() + OVERHEAD + self.units.get().map_or(0, |u| u.len() * 2));
    }
}

/// What a list was created as, which decides its class and what it allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListKind {
    ArrayList,
    LinkedList,
    Vector,
    Stack,
    ArrayDeque,
    PriorityQueue,
    /// `Arrays.asList`: elements can be set, not added.
    Fixed,
    Immutable,
    /// Part of the document in the condition of a processor.
    Frozen,
    /// An array with elements of this type.
    Array(Ty),
}

pub(crate) struct List {
    pub kind: ListKind,
    items: RefCell<Vec<Value>>,
    /// Counts additions and removals, so that loops notice them.
    changes: Cell<u32>,
    charged: Cell<usize>,
    pub tracked: Cell<bool>,
    extra: Option<Box<Extra>>,
}

/// What only few lists have.
struct Extra {
    /// The order of a priority queue.
    comparator: Held,
    /// For a `subList`: the list it is part of, and where it begins there.
    parent: Option<(Rc<List>, usize)>,
}

impl List {
    pub fn new(kind: ListKind, items: Vec<Value>) -> Rc<List> {
        Self::build(kind, items, None)
    }

    /// A priority queue with an order of its own.
    pub fn sorted_by(comparator: Value) -> Rc<List> {
        let extra = Extra { comparator: Held(comparator), parent: None };
        Self::build(ListKind::PriorityQueue, Vec::new(), Some(Box::new(extra)))
    }

    /// A part of a list. Changes to it also change the list.
    pub fn part(of: &Rc<List>, from: usize, items: Vec<Value>) -> Rc<List> {
        let extra = Extra { comparator: Held(Value::Null), parent: Some((of.clone(), from)) };
        let kind = if of.is_array() { ListKind::ArrayList } else { of.kind };
        Self::build(kind, items, Some(Box::new(extra)))
    }

    fn build(kind: ListKind, items: Vec<Value>, extra: Option<Box<Extra>>) -> Rc<List> {
        let list = List {
            extra,
            kind,
            items: RefCell::new(items),
            changes: Cell::new(0),
            charged: Cell::new(0),
            tracked: Cell::new(false),
        };
        list.recharge();
        let list = Rc::new(list);
        if list.extra.is_some() || list.items.borrow().iter().any(Value::may_refer) {
            crate::cycles::track_list(&list);
        }
        list
    }

    pub fn comparator(&self) -> Value {
        self.extra.as_ref().map_or(Value::Null, |extra| extra.comparator.0.clone())
    }

    /// Shows every value the list holds on to.
    pub fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        self.with(|items| items.iter().filter(|v| v.may_refer()).for_each(&mut *visit));
        if let Some(extra) = &self.extra {
            visit(&extra.comparator.0);
            if let Some((parent, _)) = &extra.parent {
                visit(&Value::List(parent.clone()));
            }
        }
    }

    /// Puts what a part now holds into the list it is part of.
    fn write_back(&self, len_before: usize) {
        let Some((parent, from)) = self.extra.as_ref().and_then(|extra| extra.parent.as_ref()) else {
            return;
        };
        let now = self.to_vec();
        parent.edit(|items| {
            let from = (*from).min(items.len());
            let to = (from + len_before).min(items.len());
            items.splice(from..to, now);
        });
    }

    fn recharge(&self) {
        let now = self.items.borrow().capacity() * size_of::<Value>() + OVERHEAD;
        let before = self.charged.replace(now);
        if now > before { meter::alloc(now - before) } else { meter::free(before - now) }
    }

    pub fn len(&self) -> usize {
        self.with(<[Value]>::len)
    }

    pub fn get(&self, at: usize) -> Option<Value> {
        self.with(|items| items.get(at).cloned())
    }

    pub fn changes(&self) -> u32 {
        self.changes.get()
    }

    /// A copy of the elements, for code that calls back into the script while
    /// it goes through them.
    pub fn to_vec(&self) -> Charged<Value> {
        meter::work(self.len() / 8);
        Charged::new(self.with(<[Value]>::to_vec))
    }

    /// Reads the elements without a copy. The closure must not call scripts.
    /// A list that is just being changed appears empty.
    pub fn with<T>(&self, read: impl FnOnce(&[Value]) -> T) -> T {
        match self.items.try_borrow() {
            Ok(items) => read(&items),
            Err(_) => read(&[]),
        }
    }

    /// Replaces an element and returns the old one.
    pub fn set(self: &Rc<Self>, at: usize, value: Value) -> Option<Value> {
        if value.may_refer() {
            crate::cycles::track_list(self);
        }
        let old = self.items.borrow_mut().get_mut(at).map(|slot| std::mem::replace(slot, value));
        if self.extra.is_some() {
            self.write_back(self.len());
        }
        old
    }

    /// Changes the elements. The closure must not call scripts.
    pub fn edit<T>(self: &Rc<Self>, change: impl FnOnce(&mut Vec<Value>) -> T) -> T {
        let len = self.len();
        let result = change(&mut self.items.borrow_mut());
        self.changes.set(self.changes.get().wrapping_add(1));
        self.recharge();
        if self.extra.is_some() {
            self.write_back(len);
        }
        result
    }

    pub fn push(self: &Rc<Self>, value: Value) -> Result<()> {
        if value.may_refer() {
            crate::cycles::track_list(self);
        }
        let mut items = self.items.borrow_mut();
        if items.len() == items.capacity() {
            meter::reserve(items.capacity().max(4) * size_of::<Value>())?;
        }
        items.push(value);
        let grown = items.capacity() * size_of::<Value>() + OVERHEAD;
        drop(items);
        self.changes.set(self.changes.get().wrapping_add(1));
        if grown != self.charged.get() {
            self.recharge();
        }
        if self.extra.is_some() {
            self.write_back(self.len() - 1);
        }
        Ok(())
    }

    /// Adds many. What they take is checked first.
    pub fn extend(self: &Rc<Self>, at: usize, more: Vec<Value>) -> Result<()> {
        meter::reserve((self.len() + more.len()) * size_of::<Value>())?;
        meter::work((self.len() + more.len()) / 8);
        if more.iter().any(Value::may_refer) {
            crate::cycles::track_list(self);
        }
        self.edit(|items| {
            let at = at.min(items.len());
            items.splice(at..at, more);
        });
        Ok(())
    }

    /// Forgets the elements, which ends any circle of references through here.
    pub fn take(&self) -> Vec<Value> {
        self.items.try_borrow_mut().map(|mut items| std::mem::take(&mut *items)).unwrap_or_default()
    }

    pub fn class(&self) -> Option<ClassId> {
        Some(match self.kind {
            ListKind::ArrayList => types::ARRAY_LIST,
            ListKind::LinkedList => types::LINKED_LIST,
            ListKind::Vector => types::VECTOR,
            ListKind::Stack => types::STACK,
            ListKind::ArrayDeque => types::ARRAY_DEQUE,
            ListKind::PriorityQueue => types::PRIORITY_QUEUE,
            ListKind::Fixed => types::ARRAYS_LIST,
            ListKind::Immutable => types::IMMUTABLE_LIST,
            ListKind::Frozen => types::ARRAY_LIST,
            ListKind::Array(_) => return None,
        })
    }

    /// Refuses changes to lists that cannot be changed at all.
    pub fn may_change(&self) -> Result<()> {
        match self.kind {
            ListKind::Immutable => Err(throw_bare(types::UNSUPPORTED)),
            ListKind::Frozen => Err(crate::ctx::frozen()),
            _ => Ok(()),
        }
    }

    pub fn is_array(&self) -> bool {
        matches!(self.kind, ListKind::Array(_))
    }

    /// What it is an array of, if it is one.
    pub fn element(&self) -> Option<Ty> {
        match self.kind {
            ListKind::Array(element) => Some(element),
            _ => None,
        }
    }
}

impl Drop for List {
    fn drop(&mut self) {
        meter::free(self.charged.get());
        crate::cycles::bury(self.items.get_mut().drain(..));
    }
}

/// A value inside an object. Dropping a long chain of objects would otherwise
/// recurse once for each and overflow the stack.
pub(crate) struct Held(pub Value);

impl Drop for Held {
    fn drop(&mut self) {
        if self.0.may_refer() {
            crate::cycles::bury(std::iter::once(std::mem::take(&mut self.0)));
        }
    }
}

impl Value {
    pub fn str(text: impl Into<Box<str>>) -> Value {
        Value::Str(Text::new(text))
    }

    pub fn list(items: Vec<Value>) -> Value {
        Value::List(List::new(ListKind::ArrayList, items))
    }

    pub fn array(element: Ty, items: Vec<Value>) -> Value {
        Value::List(List::new(ListKind::Array(element), items))
    }

    pub fn obj(object: impl Object) -> Value {
        let charged = size_of_val(&object) + OVERHEAD;
        meter::alloc(charged);
        Value::Obj(Rc::new(Boxed { object: Box::new(object), charged }))
    }

    /// The object behind the value, if it is of this Rust type.
    pub fn as_obj<T: Object>(&self) -> Option<&T> {
        match self {
            Value::Obj(object) => {
                let any: &dyn Any = &*object.object;
                any.downcast_ref()
            }
            _ => None,
        }
    }

    /// Whether other values can be reached from this one.
    #[inline]
    pub fn may_refer(&self) -> bool {
        matches!(self, Value::List(_) | Value::Map(_) | Value::Obj(_))
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The value a variable of a type begins with.
    pub fn zero(ty: Ty) -> Value {
        match ty.base {
            _ if ty.dims > 0 => Value::Null,
            Base::Boolean => Value::Bool(false),
            Base::Byte => Value::Byte(0),
            Base::Short => Value::Short(0),
            Base::Char => Value::Char(0),
            Base::Int => Value::Int(0),
            Base::Long => Value::Long(0),
            Base::Float => Value::Float(0.0),
            Base::Double => Value::Double(0.0),
            _ => Value::Null,
        }
    }

    /// The class of the value; none for null and arrays.
    pub fn class(&self) -> Option<ClassId> {
        Some(match self {
            Value::Null => return None,
            Value::Bool(_) => types::BOOLEAN,
            Value::Byte(_) => types::BYTE,
            Value::Short(_) => types::SHORT,
            Value::Char(_) => types::CHARACTER,
            Value::Int(_) => types::INTEGER,
            Value::Long(_) => types::LONG,
            Value::Float(_) => types::FLOAT,
            Value::Double(_) => types::DOUBLE,
            Value::Str(_) => types::STRING,
            Value::List(list) => return list.class(),
            Value::Map(map) => map.class(),
            Value::Obj(object) => object.class(),
        })
    }

    /// The type a value has while the script runs. Null has none.
    pub fn runtime_type(&self) -> Option<Ty> {
        match self {
            Value::Null => None,
            Value::List(list) => match list.kind {
                ListKind::Array(element) => Some(Ty { base: element.base, dims: element.dims + 1 }),
                _ => list.class().map(ty::class),
            },
            _ => self.class().map(ty::class),
        }
    }

    /// The class name as messages show it. Arrays read like in the source.
    pub fn class_name(&self) -> String {
        match self.runtime_type() {
            None => "null".to_string(),
            Some(t) if t.dims > 0 => t.to_string(),
            Some(t) => t.class().map_or_else(String::new, |c| c.name().to_string()),
        }
    }

    /// The name of the class as Java writes it, `[I` for an array of `int`.
    pub fn java_class(&self) -> String {
        match self.runtime_type() {
            Some(t) if t.dims > 0 => t.binary_name(),
            _ => self.class_name(),
        }
    }

    /// The type name with primitives named as such, as cast messages do.
    pub fn plain_name(&self) -> String {
        match self.runtime_type() {
            None => "null".to_string(),
            Some(t) => t.unboxed().to_string(),
        }
    }

    pub fn is_a(&self, wanted: Ty) -> bool {
        match self.runtime_type() {
            None => false,
            Some(own) => wanted.is_def() || own.is_a(wanted.boxed()),
        }
    }

    // Reading values whose type the compiler or a check made sure of.

    #[inline]
    pub fn to_f64(&self) -> f64 {
        match self {
            Value::Double(v) => *v,
            Value::Float(v) => *v as f64,
            _ => self.to_i64() as f64,
        }
    }

    #[inline]
    pub fn to_i64(&self) -> i64 {
        match self {
            Value::Int(v) => *v as i64,
            Value::Long(v) => *v,
            Value::Double(v) => *v as i64,
            Value::Float(v) => *v as i64,
            Value::Byte(v) => *v as i64,
            Value::Short(v) => *v as i64,
            Value::Char(v) => *v as i64,
            _ => 0,
        }
    }

    pub fn to_i32(&self) -> i32 {
        match self {
            Value::Int(v) => *v,
            Value::Double(v) => *v as i32,
            Value::Float(v) => *v as i32,
            _ => self.to_i64() as i32,
        }
    }

    pub fn is_number(&self) -> bool {
        matches!(
            self,
            Value::Byte(_)
                | Value::Short(_)
                | Value::Int(_)
                | Value::Long(_)
                | Value::Float(_)
                | Value::Double(_)
        )
    }

    pub fn truth(&self) -> bool {
        matches!(self, Value::Bool(true))
    }

    /// The text of a string argument. Null is an error, as calling a method
    /// on it would be in Java.
    pub fn text(&self) -> Result<&Rc<Text>> {
        match self {
            Value::Str(text) => Ok(text),
            Value::Null => Err(null_pointer("Cannot invoke a method on a string that is null")),
            _ => Err(class_cast(format!(
                "class {} cannot be cast to class java.lang.String",
                self.class_name()
            ))),
        }
    }

    pub fn as_str(&self) -> Result<&str> {
        self.text().map(|t| t.as_str())
    }

    /// `toString()`, or `null`.
    pub fn show(&self, out: &mut Out) -> Result<()> {
        match self {
            Value::Null => out.push("null"),
            Value::Bool(v) => out.push(if *v { "true" } else { "false" }),
            Value::Byte(_) | Value::Short(_) | Value::Int(_) | Value::Long(_) => {
                out.push(&self.to_i64().to_string())
            }
            Value::Char(v) => out.push(&String::from_utf16_lossy(&[*v])),
            Value::Float(v) => out.push(&java_float(*v)),
            Value::Double(v) => out.push(&java_double(*v)),
            Value::Str(text) => out.push(text.as_str()),
            Value::List(list) if list.is_array() => out.push(&array_name(self)),
            Value::List(list) => out.nested(|out| {
                out.push("[")?;
                for (i, item) in list.to_vec().iter().enumerate() {
                    if i > 0 {
                        out.push(", ")?;
                    }
                    match item {
                        Value::List(inner) if Rc::ptr_eq(inner, list) => out.push("(this Collection)")?,
                        _ => item.show(out)?,
                    }
                }
                out.push("]")
            }),
            Value::Map(map) => out.nested(|out| map.show(out)),
            Value::Obj(object) => out.nested(|out| object.show(out)),
        }
    }

    pub fn to_text(&self) -> Result<String> {
        let mut out = Out::new();
        self.show(&mut out)?;
        Ok(out.finish())
    }

    /// The same object, or the same primitive value.
    pub fn same(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Str(a), Value::Str(b)) => Rc::ptr_eq(a, b),
            (Value::List(a), Value::List(b)) => Rc::ptr_eq(a, b),
            (Value::Map(a), Value::Map(b)) => Rc::ptr_eq(a, b),
            (Value::Obj(a), Value::Obj(b)) => Rc::ptr_eq(a, b),
            _ => self.equals(other),
        }
    }

    /// Java's `equals`, by which 1 and 1L differ.
    pub fn equals(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Byte(a), Value::Byte(b)) => a == b,
            (Value::Short(a), Value::Short(b)) => a == b,
            (Value::Char(a), Value::Char(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Long(a), Value::Long(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => float_bits(*a) == float_bits(*b),
            (Value::Double(a), Value::Double(b)) => double_bits(*a) == double_bits(*b),
            (Value::Str(a), Value::Str(b)) => {
                meter::work(a.text.len() / 64);
                Rc::ptr_eq(a, b) || a.text == b.text
            }
            (Value::List(a), Value::List(b)) => {
                Rc::ptr_eq(a, b) || (!a.is_array() && !b.is_array() && same_items(a, b))
            }
            (Value::Map(a), Value::Map(b)) => Rc::ptr_eq(a, b) || deeper(|| a.equals(b)),
            (Value::Obj(a), Value::Obj(b)) => Rc::ptr_eq(a, b) || deeper(|| a.equals(other)),
            // Values read from a document compare with ordinary lists.
            (Value::Obj(a), Value::List(_)) => deeper(|| a.equals(other)),
            (Value::List(_), Value::Obj(b)) => deeper(|| b.equals(self)),
            _ => false,
        }
    }

    pub fn hash_code(&self) -> i32 {
        match self {
            Value::Null => 0,
            Value::Bool(v) => {
                if *v {
                    1231
                } else {
                    1237
                }
            }
            Value::Byte(v) => *v as i32,
            Value::Short(v) => *v as i32,
            Value::Char(v) => *v as i32,
            Value::Int(v) => *v,
            Value::Long(v) => hash_long(*v),
            Value::Float(v) => float_bits(*v) as i32,
            Value::Double(v) => hash_long(double_bits(*v) as i64),
            Value::Str(text) => {
                meter::work(text.text.len() / 32);
                text.hash_code()
            }
            Value::List(list) if list.is_array() => 0,
            Value::List(list) => match meter::descend(1) {
                Ok(_depth) if !meter::exhausted() => list.with(|items| {
                    meter::work(items.len());
                    items.iter().fold(1i32, |h, v| h.wrapping_mul(31).wrapping_add(v.hash_code()))
                }),
                _ => 0,
            },
            Value::Map(map) => match meter::descend(1) {
                Ok(_depth) if !meter::exhausted() => map.hash_code(),
                _ => 0,
            },
            Value::Obj(object) => match meter::descend(1) {
                Ok(_depth) if !meter::exhausted() => object.hash_code(),
                _ => 0,
            },
        }
    }

    /// `compareTo`. Fails for values that have no order among themselves.
    pub fn compare(&self, other: &Value) -> Result<Ordering> {
        let order = match (self, other) {
            (Value::Null, _) | (_, Value::Null) => {
                return Err(null_pointer(
                    "Cannot invoke \"java.lang.Comparable.compareTo(Object)\" because a value is null",
                ));
            }
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Byte(a), Value::Byte(b)) => Some(a.cmp(b)),
            (Value::Short(a), Value::Short(b)) => Some(a.cmp(b)),
            (Value::Char(a), Value::Char(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Long(a), Value::Long(b)) => Some(a.cmp(b)),
            (Value::Float(a), Value::Float(b)) => Some(compare_doubles(*a as f64, *b as f64)),
            (Value::Double(a), Value::Double(b)) => Some(compare_doubles(*a, *b)),
            (Value::Str(a), Value::Str(b)) => {
                meter::work(a.text.len().min(b.text.len()) / 64);
                Some(compare_texts(a, b))
            }
            (Value::Obj(a), _) => a.compare(other),
            _ => None,
        };
        order.ok_or_else(|| {
            let (a, b) = (self.class_name(), other.class_name());
            match self.runtime_type() {
                Some(own) if !self.may_refer() || a != b => ops::wrong_class(other, own),
                _ => ops::wrong_class(self, ty::class(types::COMPARABLE)),
            }
        })
    }
}

/// Java orders strings by UTF-16 units, which differs from the order of code
/// points once characters beyond the basic plane are involved.
fn compare_texts(a: &Text, b: &Text) -> Ordering {
    if a.ascii || b.ascii { a.text.cmp(&b.text) } else { a.text.encode_utf16().cmp(b.text.encode_utf16()) }
}

/// `Double.compare`: NaN is the largest, and -0.0 is less than 0.0.
pub(crate) fn compare_doubles(a: f64, b: f64) -> Ordering {
    match a.partial_cmp(&b) {
        Some(Ordering::Equal) => (double_bits(a) as i64).cmp(&(double_bits(b) as i64)),
        Some(order) => order,
        None => a.is_nan().cmp(&b.is_nan()),
    }
}

fn float_bits(v: f32) -> u32 {
    if v.is_nan() { 0x7fc0_0000 } else { v.to_bits() }
}

pub(crate) fn double_bits(v: f64) -> u64 {
    if v.is_nan() { 0x7ff8_0000_0000_0000 } else { v.to_bits() }
}

pub(crate) fn hash_long(v: i64) -> i32 {
    (v ^ ((v as u64) >> 32) as i64) as i32
}

/// Goes one level deeper in a comparison, unless that is too deep.
fn deeper(compare: impl FnOnce() -> bool) -> bool {
    match meter::descend(1) {
        Ok(_depth) => compare(),
        Err(_) => false,
    }
}

fn same_items(a: &List, b: &List) -> bool {
    a.len() == b.len()
        && deeper(|| {
            a.with(|a| {
                b.with(|b| {
                    a.iter().zip(b).all(|(a, b)| {
                        meter::work(1);
                        !meter::exhausted() && a.equals(b)
                    })
                })
            })
        })
}

/// Arrays print as a type code and an address, which no script can rely on.
fn array_name(value: &Value) -> String {
    value.runtime_type().map_or_else(String::new, |own| own.binary_name() + "@1")
}
