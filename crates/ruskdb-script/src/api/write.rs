//! `field('a.b')` over the source of a document that is being changed, and
//! `metadata()` next to it.

use std::cell::RefCell;
use std::rc::Rc;

use super::{Builder, Members, map as maps, may_resize};
use crate::context::Context;
use crate::error::{
    Result, class_cast, illegal_argument, illegal_state, index_out_of_bounds, null_pointer, throw_bare,
    unsupported,
};
use crate::map::{Map, MapKind};
use crate::ops::wrong_class;
use crate::time::Temporal;
use crate::time::zone::Zone;
use crate::types::{self, ClassId, ty};
use crate::value::{List, ListKind, Object, Value};
use crate::vm::Vm;
use crate::walk::{Cursor, Walk};

/// A place in the source by its path, from the document or from an object in
/// it. `move` changes both.
struct WriteField {
    root: RefCell<Value>,
    path: RefCell<Option<String>>,
    /// The conditions of processors get fields that only read.
    class: ClassId,
}

impl Object for WriteField {
    fn class(&self) -> ClassId {
        self.class
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        visit(&self.root.borrow());
    }
}

/// One of the objects in a field, with the field it belongs to.
struct NestedDocument {
    parent: Value,
    doc: Value,
}

impl Object for NestedDocument {
    fn class(&self) -> ClassId {
        types::NESTED_DOCUMENT
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        visit(&self.parent);
        visit(&self.doc);
    }
}

fn own(on: &Value) -> Result<&WriteField> {
    on.as_obj().ok_or_else(|| wrong_class(on, ty::class(types::WRITE_FIELD)))
}

fn as_map(value: &Value) -> Option<&Rc<Map>> {
    match value {
        Value::Map(map) if !map.set => Some(map),
        _ => None,
    }
}

/// Java's `split`: empty parts at the end do not count.
fn segments(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = path.split('.').collect();
    while parts.len() > 1 && parts.last().is_some_and(|part| part.is_empty()) {
        parts.pop();
    }
    parts
}

impl WriteField {
    fn made(root: Value, path: &Value, class: ClassId) -> Value {
        let path = RefCell::new(path.as_str().ok().map(str::to_string));
        Value::obj(WriteField { root: RefCell::new(root), path, class })
    }

    fn path(&self) -> Result<String> {
        self.path.borrow().clone().ok_or_else(|| {
            null_pointer("Cannot invoke \"String.indexOf(int)\" because \"this.path\" is null")
        })
    }

    /// The map that holds the value and its key there. Where the path does not
    /// lead to another object, all that is left of it may be a key with dots.
    /// Objects on the way are made if `create` says so; otherwise there is no
    /// such place.
    fn place(&self, vm: &mut Vm, create: bool) -> Result<Option<(Rc<Map>, Value)>> {
        let path = self.path()?;
        let Some(mut map) = as_map(&self.root.borrow()).cloned() else { return Ok(None) };
        let parts = segments(&path);
        let mut rest = path.as_str();
        for (at, part) in parts.iter().enumerate().take(parts.len() - 1) {
            let next = match map.get_str(part) {
                Some(Value::Map(next)) if !next.set => next,
                _ if map.get_str(rest).is_some() => return Ok(Some((map, Value::str(rest)))),
                None | Some(Value::Null) if create => {
                    let next = Map::new(MapKind::Hash);
                    maps::insert(vm, &map, Value::str(*part), Value::Map(next.clone()))?;
                    next
                }
                Some(other) if create => {
                    return Err(illegal_argument(format!(
                        "Segment [{at}:'{part}'] has value [{}] of type [{}]",
                        other.to_text()?,
                        other.class_name()
                    )));
                }
                _ => return Ok(None),
            };
            map = next;
            rest = &rest[part.len() + 1..];
        }
        Ok(Some((map, Value::str(parts[parts.len() - 1]))))
    }

    /// The value, if there is one. It may be null.
    fn value(&self, vm: &mut Vm) -> Result<Option<Value>> {
        Ok(self.place(vm, false)?.and_then(|(map, key)| map.get(&key)))
    }

    fn set(&self, vm: &mut Vm, value: Value) -> Result<()> {
        if let Some((map, key)) = self.place(vm, true)? {
            maps::insert(vm, &map, key, value)?;
        }
        Ok(())
    }

    fn remove(&self, vm: &mut Vm) -> Result<Option<Value>> {
        match self.place(vm, false)? {
            Some((map, key)) if map.contains(&key) => maps::take_out(vm, &map, &key),
            _ => Ok(None),
        }
    }

    fn size(&self, vm: &mut Vm) -> Result<usize> {
        Ok(match self.value(vm)? {
            None => 0,
            Some(Value::List(list)) => list.len(),
            Some(_) => 1,
        })
    }

    /// `move` and `overwrite`, whose target is a path from the same object or
    /// another field, which may be of another object.
    fn relocate(&self, vm: &mut Vm, name: &str, to: &Value, may_replace: bool) -> Result<()> {
        let (root, path) = match (to, to.as_obj::<WriteField>()) {
            (Value::Str(path), _) => (self.root.borrow().clone(), path.as_str().to_string()),
            (_, Some(field)) => (field.root.borrow().clone(), field.path()?),
            _ => {
                return Err(illegal_argument(format!(
                    "Cannot call {name} with [{}], must be String or WriteField, not [{}]",
                    to.to_text()?,
                    to.class_name()
                )));
            }
        };
        let (root, at) = (RefCell::new(root), RefCell::new(Some(path.clone())));
        let target = WriteField { root, path: at, class: self.class };
        if !may_replace && target.size(vm)? > 0 {
            return Err(illegal_argument(format!("Cannot move to non-empty destination [{path}]")));
        }
        match self.remove(vm)? {
            Some(value) => target.set(vm, value)?,
            None if may_replace => _ = target.remove(vm)?,
            None => {}
        }
        self.root.swap(&target.root);
        self.path.swap(&target.path);
        Ok(())
    }

    fn walk(&self, vm: &mut Vm) -> Result<Walk> {
        Ok(match self.value(vm)? {
            None => Walk::items(Vec::new()),
            Some(list @ Value::List(_)) if self.class == types::WRITE_FIELD => Walk::over(vm, &list)?,
            Some(Value::List(list)) => Walk::Items(list.to_vec()),
            Some(one) => Walk::items(vec![one]),
        })
    }

    fn get(&self, vm: &mut Vm, at: i32, default: &Value) -> Result {
        let found = match self.value(vm)? {
            Some(Value::List(list)) => match usize::try_from(at) {
                Ok(at) => list.get(at),
                Err(_) => {
                    let message = format!("Index {at} out of bounds for length {}", list.len());
                    return Err(index_out_of_bounds(message));
                }
            },
            Some(one) if at == 0 => Some(one),
            _ => None,
        };
        Ok(found.unwrap_or_else(|| default.clone()))
    }

    fn has(&self, vm: &mut Vm, test: &Value) -> Result {
        let mut walk = self.walk(vm)?;
        while let Some(value) = walk.next()? {
            if vm.call_bool(test, &[value])? {
                return Ok(Value::Bool(true));
            }
        }
        Ok(Value::Bool(false))
    }

    // Objects in a field.

    /// The field as a list of objects. One object becomes a list of itself.
    fn docs(&self, vm: &mut Vm) -> Result<Rc<List>> {
        let list = match self.value(vm)? {
            Some(Value::List(list)) => return Ok(list),
            None => List::new(ListKind::ArrayList, Vec::new()),
            Some(one @ Value::Map(_)) => List::new(ListKind::ArrayList, vec![one]),
            Some(other) => {
                return Err(illegal_state(format!(
                    "Unexpected value [{}] of type [{}] at path [{}], expected Map or List of Map",
                    other.to_text()?,
                    other.class_name(),
                    self.path()?
                )));
            }
        };
        self.set(vm, Value::List(list.clone()))?;
        Ok(list)
    }

    /// The object at a position, with new ones up to there. The first one of
    /// a field that is not there yet stands without a list.
    fn doc(&self, vm: &mut Vm, at: Option<i32>) -> Result {
        if at.unwrap_or(0) == 0 && self.value(vm)?.is_none() {
            let doc = Value::Map(Map::new(MapKind::Hash));
            self.set(vm, doc.clone())?;
            return Ok(doc);
        }
        let list = self.docs(vm)?;
        let at = at.unwrap_or(list.len() as i32);
        let Ok(place) = usize::try_from(at) else {
            return Err(index_out_of_bounds(format!("Index {at} out of bounds for length {}", list.len())));
        };
        while list.len() <= place {
            may_resize(&list)?;
            list.push(Value::Map(Map::new(MapKind::Hash)))?;
            vm.check()?;
        }
        let doc = list.get(place).unwrap_or_default();
        match as_map(&doc) {
            Some(_) => Ok(doc),
            None => Err(wrong_class(&doc, ty::class(types::MAP))),
        }
    }
}

/// Calls `run` with the field and gives the field back, for chains of calls.
macro_rules! chained {
    ($run:expr) => {
        |vm, a| {
            let run: fn(&mut Vm, &WriteField, &[Value]) -> Result<()> = $run;
            run(vm, own(&a[0])?, a)?;
            Ok(a[0].clone())
        }
    };
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::WRITE_FUNCTIONS).fixed("WriteField field(String)", |vm, a| {
        // In a pipeline `ctx` is the document itself.
        let root = match vm.program.context {
            Context::Ingest => vm.globals.subject.clone(),
            _ => as_map(&vm.globals.subject).and_then(|ctx| ctx.get_str("_source")).unwrap_or_default(),
        };
        Ok(WriteField::made(root, &a[0], types::WRITE_FIELD))
    });
    b.class(types::SOURCE_FUNCTIONS).fixed("SourceMapField field(String)", |vm, a| {
        Ok(WriteField::made(vm.globals.subject.clone(), &a[0], types::SOURCE_FIELD))
    });
    for class in [types::SOURCE_FIELD, types::WRITE_FIELD] {
        b.class(class)
            .method("boolean exists()", |vm, a| Ok(Value::Bool(own(&a[0])?.value(vm)?.is_some())))
            .method("def get(def)", |vm, a| Ok(own(&a[0])?.value(vm)?.unwrap_or_else(|| a[1].clone())))
            .method("def get(int, def)", |vm, a| own(&a[0])?.get(vm, a[1].to_i32(), &a[2]))
            .method("boolean hasValue(Predicate)", |vm, a| own(&a[0])?.has(vm, &a[1]))
            .method("Iterator iterator()", |vm, a| Ok(Cursor::value(own(&a[0])?.walk(vm)?)));
    }
    b.class(types::WRITE_FIELD)
        .method("WriteField move(def)", chained!(|vm, field, a| field.relocate(vm, "move", &a[1], false)))
        .method(
            "WriteField overwrite(def)",
            chained!(|vm, field, a| field.relocate(vm, "overwrite", &a[1], true)),
        )
        .method("void remove()", |vm, a| own(&a[0])?.remove(vm).map(|_| Value::Null))
        .method("WriteField set(def)", chained!(|vm, field, a| field.set(vm, a[1].clone())))
        .method("WriteField append(def)", chained!(append))
        .method("WriteField transform(Function)", chained!(transform))
        .method("WriteField deduplicate()", chained!(deduplicate))
        .method("WriteField removeValuesIf(Predicate)", chained!(remove_if))
        .method("WriteField removeValue(int)", chained!(remove_at))
        .method("NestedDocument doc()", |vm, a| nested(&a[0], own(&a[0])?.doc(vm, None)?))
        .method("NestedDocument doc(int)", |vm, a| nested(&a[0], own(&a[0])?.doc(vm, Some(a[1].to_i32()))?))
        .method("Iterable docs()", all_docs);
    install_nested(b);
    install_metadata(b);
}

fn append(vm: &mut Vm, field: &WriteField, a: &[Value]) -> Result<()> {
    match field.value(vm)? {
        Some(Value::List(list)) => {
            may_resize(&list)?;
            list.push(a[1].clone())
        }
        None | Some(Value::Null) => field.set(vm, Value::list(vec![a[1].clone()])),
        Some(one) => field.set(vm, Value::list(vec![one, a[1].clone()])),
    }
}

fn transform(vm: &mut Vm, field: &WriteField, a: &[Value]) -> Result<()> {
    match field.value(vm)? {
        None => Ok(()),
        Some(Value::List(list)) => {
            list.may_change()?;
            for (at, item) in list.to_vec().enumerate() {
                let new = vm.call(&a[1], &[item])?;
                list.set(at, new);
            }
            Ok(())
        }
        Some(one) => {
            let new = vm.call(&a[1], &[one])?;
            field.set(vm, new)
        }
    }
}

/// Keeps the elements of a list that `keep` says so of.
fn filter(vm: &mut Vm, list: &Rc<List>, mut keep: impl FnMut(&mut Vm, &Value) -> Result<bool>) -> Result<()> {
    may_resize(list)?;
    let mut kept = Vec::new();
    for item in list.to_vec() {
        if keep(vm, &item)? {
            kept.push(item);
        }
    }
    list.edit(|items| *items = kept);
    Ok(())
}

fn deduplicate(vm: &mut Vm, field: &WriteField, _: &[Value]) -> Result<()> {
    let Some(Value::List(list)) = field.value(vm)? else { return Ok(()) };
    let seen = Map::new_set(MapKind::Hash);
    filter(vm, &list, |vm, item| Ok(maps::insert(vm, &seen, item.clone(), Value::Bool(true))?.0))
}

fn remove_if(vm: &mut Vm, field: &WriteField, a: &[Value]) -> Result<()> {
    match field.value(vm)? {
        None => {}
        Some(Value::List(list)) => {
            filter(vm, &list, |vm, item| Ok(!vm.call_bool(&a[1], std::slice::from_ref(item))?))?
        }
        Some(one) => {
            if vm.call_bool(&a[1], &[one])? {
                field.remove(vm)?;
            }
        }
    }
    Ok(())
}

fn remove_at(vm: &mut Vm, field: &WriteField, a: &[Value]) -> Result<()> {
    let at = a[1].to_i32();
    match field.value(vm)? {
        Some(Value::List(list)) => match usize::try_from(at) {
            Ok(at) if at < list.len() => {
                may_resize(&list)?;
                list.edit(|items| _ = items.remove(at));
            }
            Ok(_) => {}
            Err(_) => {
                return Err(index_out_of_bounds(format!(
                    "Index {at} out of bounds for length {}",
                    list.len()
                )));
            }
        },
        Some(_) if at == 0 => _ = field.remove(vm)?,
        _ => {}
    }
    Ok(())
}

fn nested(parent: &Value, doc: Value) -> Result {
    Ok(Value::obj(NestedDocument { parent: parent.clone(), doc }))
}

fn all_docs(vm: &mut Vm, a: &[Value]) -> Result {
    let field = own(&a[0])?;
    let items = match field.value(vm)? {
        None => Vec::new(),
        Some(Value::List(list)) => list.to_vec().into_vec(),
        Some(one @ Value::Map(_)) => vec![one],
        Some(other) => {
            return Err(illegal_state(format!(
                "Unexpected value [{}] of type [{}] at [{}] for docs()",
                other.to_text()?,
                other.class_name(),
                field.path()?
            )));
        }
    };
    let mut docs = Vec::with_capacity(items.len());
    for (at, item) in items.into_iter().enumerate() {
        if as_map(&item).is_none() {
            return Err(illegal_state(format!(
                "Unexpected value [{}] of type [{}] at [{}] and index [{at}] for docs() iterator",
                item.to_text()?,
                item.class_name(),
                field.path()?
            )));
        }
        docs.push(nested(&a[0], item)?);
    }
    Ok(Value::list(docs))
}

fn install_nested(b: &mut Builder) {
    fn doc(on: &Value) -> Result<&NestedDocument> {
        on.as_obj().ok_or_else(|| wrong_class(on, ty::class(types::NESTED_DOCUMENT)))
    }
    fn size(on: &Value) -> Result<usize> {
        Ok(as_map(&doc(on)?.doc).map_or(0, |map| map.len()))
    }
    b.class(types::NESTED_DOCUMENT)
        .method("WriteField field(String)", |_, a| {
            Ok(WriteField::made(doc(&a[0])?.doc.clone(), &a[1], types::WRITE_FIELD))
        })
        .method("Stream fields(String)", |_, _| Err(unsupported("unimplemented")))
        .method("boolean exists()", |_, a| Ok(Value::Bool(!doc(&a[0])?.doc.is_null())))
        .method("boolean isEmpty()", |_, a| Ok(Value::Bool(size(&a[0])? == 0)))
        .method("int size()", |_, a| Ok(Value::Int(size(&a[0])? as i32)))
        .method("void remove()", |vm, a| {
            let NestedDocument { parent, doc } = doc(&a[0])?;
            let field = own(parent)?;
            let Some(Value::List(list)) = field.value(vm)? else {
                return field.remove(vm).map(|_| Value::Null);
            };
            filter(vm, &list, |_, item| Ok(!item.same(doc)))?;
            Ok(Value::Null)
        });
}

// Metadata.

/// `metadata()`. The class says which of its members there are.
struct Metadata {
    ctx: Value,
    class: ClassId,
}

impl Object for Metadata {
    fn class(&self) -> ClassId {
        self.class
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        visit(&self.ctx);
    }
}

fn part(on: &Value, key: &str) -> Result {
    let Some(Metadata { ctx, .. }) = on.as_obj() else {
        return Err(wrong_class(on, ty::class(types::METADATA)));
    };
    Ok(as_map(ctx).and_then(|ctx| ctx.get_str(key)).unwrap_or_default())
}

/// What a document that is about to be made does not have yet.
fn later(on: &Value, key: &str) -> Result {
    let Some(Metadata { ctx, class }) = on.as_obj() else {
        return Err(wrong_class(on, ty::class(types::METADATA)));
    };
    match as_map(ctx).and_then(|ctx| ctx.get_str(key)) {
        Some(value) => Ok(value),
        None if *class == types::METADATA => {
            Err(unsupported(format!("{} is unavailable for insert", &key[1..])))
        }
        None => Ok(Value::Null),
    }
}

fn set_part(vm: &mut Vm, a: &[Value], key: &str) -> Result {
    let Some(Metadata { ctx, .. }) = a[0].as_obj() else {
        return Err(wrong_class(&a[0], ty::class(types::METADATA)));
    };
    maps::put(vm, ctx, Value::str(key), a[1].clone())?;
    Ok(Value::Null)
}

fn whole(on: &Value, key: &str) -> Result {
    match later(on, key)? {
        value if value.is_number() => Ok(Value::Long(value.to_i64())),
        Value::Null => Err(throw_bare(types::NULL_POINTER)),
        other => Err(class_cast(format!("Cannot cast {} to java.lang.Number", other.class_name()))),
    }
}

/// What the metadata of all contexts have.
fn common(members: Members<'_>) -> Members<'_> {
    members
        .method("String getIndex()", |_, a| part(&a[0], "_index"))
        .method("String getId()", |_, a| part(&a[0], "_id"))
        .method("String getRouting()", |_, a| later(&a[0], "_routing"))
        .method("long getVersion()", |_, a| whole(&a[0], "_version"))
}

fn with_operation(members: Members<'_>) -> Members<'_> {
    members.method("String getOp()", |_, a| part(&a[0], "op")).method("void setOp(String)", |vm, a| {
        let new = part(&a[0], "_version")?.is_null();
        crate::ctx::check_operation(vm.program.context, new, &a[1])?;
        set_part(vm, a, "op")
    })
}

fn with_setters(members: Members<'_>) -> Members<'_> {
    members
        .method("void setIndex(String)", |vm, a| set_part(vm, a, "_index"))
        .method("void setId(String)", |vm, a| set_part(vm, a, "_id"))
        .method("void setRouting(String)", |vm, a| set_part(vm, a, "_routing"))
        .method("void setVersion(long)", |vm, a| set_part(vm, a, "_version"))
}

fn with_time(members: Members<'_>) -> Members<'_> {
    members.method("ZonedDateTime getNow()", |_, a| {
        let at = match part(&a[0], "_now")? {
            Value::Long(millis) => crate::time::calendar::Instant::from_millis(millis),
            _ => super::time::now(),
        };
        Temporal::at_zone(at, Zone::UTC).map(Value::obj)
    })
}

fn install_metadata(b: &mut Builder) {
    macro_rules! metadata {
        ($($functions:ident $class:ident;)*) => {
            $(b.class(types::$functions).fixed("Metadata metadata()", |vm, _| {
                Ok(Value::obj(Metadata { ctx: vm.globals.subject.clone(), class: types::$class }))
            }).returning(types::$class);)*
        };
    }
    metadata! {
        UPDATE_FUNCTIONS METADATA;
        BY_QUERY_FUNCTIONS BY_QUERY_METADATA;
        REINDEX_FUNCTIONS REINDEX_METADATA;
        INGEST_FUNCTIONS INGEST_METADATA;
    }
    with_time(with_operation(common(b.class(types::METADATA))));
    with_operation(common(b.class(types::BY_QUERY_METADATA)));
    with_setters(with_operation(common(b.class(types::REINDEX_METADATA))))
        .method("boolean isVersionInternal()", |_, a| Ok(Value::Bool(part(&a[0], "_version")?.is_null())))
        .method("void setVersionToInternal()", |vm, a| {
            set_part(vm, &[a[0].clone(), Value::Null], "_version")
        });
    with_time(with_setters(common(b.class(types::INGEST_METADATA))))
        .method("String getVersionType()", |_, a| part(&a[0], "_version_type"))
        .method("void setVersionType(String)", |vm, a| set_part(vm, a, "_version_type"));
}

// For `Field`, the class above.

pub(super) fn name_of(_: &mut Vm, on: &Value) -> Option<String> {
    own(on).ok()?.path().ok()
}

pub(super) fn size_of(vm: &mut Vm, on: &Value) -> Result<Option<usize>> {
    match on.as_obj::<WriteField>() {
        Some(field) => field.size(vm).map(Some),
        None => Ok(None),
    }
}

pub(super) fn walk(vm: &mut Vm, on: &Value) -> Result<Option<Walk>> {
    match on.as_obj::<WriteField>() {
        Some(field) => field.walk(vm).map(Some),
        None => Ok(None),
    }
}
